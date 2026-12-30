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

//! End-to-end tests for the admin HTTP server. Each test starts a real
//! `AdminServer` on its selected port and talks to it with `reqwest::blocking`.
//!
//! `AdminServer::new` picks a port from a small fixed range, so the tests are
//! serialized with a process-wide mutex to keep them deterministic. The server
//! is stopped with its `Arc<AtomicBool>` shutdown flag.

use photo_frame_manager::admin_server::{AdminServer, MAX_BODY_BYTES};
use photo_frame_manager::config::{AspectRatioMode, Config, RemoteSourceConfig};
use photo_frame_manager::import::remote::SyncTrigger;
use photo_frame_manager::index;
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static SERVER_LOCK: Mutex<()> = Mutex::new(());

const USERNAME: &str = "photo-frame";
const PASSWORD: &str = "testpass";
// base64("photo-frame:testpass"), used by the raw-socket tests.
const BASIC_AUTH: &str = "Basic cGhvdG8tZnJhbWU6dGVzdHBhc3M=";

struct TestServer {
    port: u16,
    server: Arc<AdminServer>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    client: Client,
    // Held for the lifetime of the server so only one test uses the port range.
    _lock: MutexGuard<'static, ()>,
}

fn staged_source(source_type: &str, name: &str, params: &[(&str, &str)]) -> RemoteSourceConfig {
    RemoteSourceConfig {
        source_type: source_type.to_string(),
        name: name.to_string(),
        params: params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<HashMap<_, _>>(),
        check_interval_seconds: 3600,
    }
}

/// A minimal valid config used as the base for `with_config_save`. Only
/// `remote_sources` changes when the user finishes setup.
fn base_config(photos_dir: &std::path::Path) -> Config {
    Config {
        photos_dir: photos_dir.to_path_buf(),
        display_socket_path: PathBuf::from("/run/photo-frame/photo-frame.sock"),
        control_socket_path: PathBuf::from("/run/photo-frame/control.sock"),
        native_resolution: "1024x768".to_string(),
        aspect_ratio_mode: AspectRatioMode::Fit,
        batch_delete_size: 10,
        log_max_size: 2048,
        log_max_files: 3,
        shutdown_on_hdmi_disconnect_seconds: 0,
        remote_sources: Vec::new(),
    }
}

impl TestServer {
    fn start() -> Self {
        Self::start_with(Vec::new())
    }

    fn start_with(sources: Vec<RemoteSourceConfig>) -> Self {
        Self::start_full(sources, None, None, None, None)
    }

    fn start_with_status(sources: Vec<RemoteSourceConfig>, status_path: Option<PathBuf>) -> Self {
        Self::start_full(sources, status_path, None, None, None)
    }

    fn start_with_config_save(
        sources: Vec<RemoteSourceConfig>,
        path: PathBuf,
        base: Config,
    ) -> Self {
        Self::start_full(sources, None, Some((path, base)), None, None)
    }

    fn start_with_library(
        sources: Vec<RemoteSourceConfig>,
        photos_dir: PathBuf,
        dedup_set: Arc<Mutex<HashSet<u64>>>,
    ) -> Self {
        Self::start_full(sources, None, None, Some((photos_dir, dedup_set)), None)
    }

    fn start_with_sync_trigger(
        sources: Vec<RemoteSourceConfig>,
        trigger: Arc<SyncTrigger>,
    ) -> Self {
        Self::start_full(sources, None, None, None, Some(trigger))
    }

    fn start_full(
        sources: Vec<RemoteSourceConfig>,
        status_path: Option<PathBuf>,
        save_target: Option<(PathBuf, Config)>,
        library: Option<(PathBuf, Arc<Mutex<HashSet<u64>>>)>,
        sync_trigger: Option<Arc<SyncTrigger>>,
    ) -> Self {
        let lock = SERVER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut server =
            AdminServer::new(PASSWORD.to_string(), sources).expect("create admin server");
        if let Some(path) = status_path {
            server = server.with_status_path(path);
        }
        if let Some((path, base)) = save_target {
            server = server.with_config_save(path, base);
        }
        if let Some((photos_dir, dedup_set)) = library {
            server = server.with_photos_dir(photos_dir).with_dedup_set(dedup_set);
        }
        if let Some(trigger) = sync_trigger {
            server = server.with_sync_trigger(trigger);
        }
        let server = Arc::new(server);
        let port = server.port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build HTTP client");

        let thread_server = server.clone();
        let thread_shutdown = shutdown.clone();
        let handle = thread::spawn(move || {
            thread_server
                .run(thread_shutdown)
                .expect("admin server should run");
        });

        // Wait until the listener accepts connections. The unauthenticated GET
        // returns 401 once the server is up, so a response means "ready".
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match client.get(format!("http://127.0.0.1:{port}/")).send() {
                Ok(_) => break,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("admin server did not start on port {port}: {e}"),
            }
        }

        TestServer {
            port,
            server,
            shutdown,
            handle: Some(handle),
            client,
            _lock: lock,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    fn get(&self, path: &str) -> Response {
        self.client
            .get(self.url(path))
            .basic_auth(USERNAME, Some(PASSWORD))
            .send()
            .expect("GET request")
    }

    fn post_form(&self, path: &str, form: &[(&str, &str)]) -> Response {
        self.client
            .post(self.url(path))
            .basic_auth(USERNAME, Some(PASSWORD))
            .form(form)
            .send()
            .expect("form POST request")
    }

    fn post_empty_form(&self, path: &str) -> Response {
        self.client
            .post(self.url(path))
            .basic_auth(USERNAME, Some(PASSWORD))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("")
            .send()
            .expect("empty form POST request")
    }

    fn post_json(&self, path: &str, body: &str) -> Response {
        self.client
            .post(self.url(path))
            .basic_auth(USERNAME, Some(PASSWORD))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .expect("JSON POST request")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn location(response: &Response) -> String {
    response
        .headers()
        .get("Location")
        .expect("Location header")
        .to_str()
        .expect("Location should be ASCII")
        .to_string()
}

fn content_type(response: &Response) -> String {
    response
        .headers()
        .get("Content-Type")
        .expect("Content-Type header")
        .to_str()
        .expect("Content-Type should be ASCII")
        .to_string()
}

/// Send raw bytes, half-close the write side, and return the raw response.
fn raw_exchange(port: u16, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect raw client");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream.write_all(request).expect("write raw request");
    stream.flush().expect("flush raw request");
    stream.shutdown(Shutdown::Write).expect("half-close client");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read raw response");
    String::from_utf8_lossy(&response).into_owned()
}

#[test]
fn form_dropbox_save_redirects_and_stages_source() {
    let s = TestServer::start();

    let response = s.post_form(
        "/api/sources/dropbox",
        &[
            ("name", "My Dropbox"),
            ("access_token", "sl.test-token"),
            ("folder", "/Photos"),
            ("check_interval_seconds", "3600"),
        ],
    );

    assert_eq!(response.status(), 303);
    assert_eq!(location(&response), "/sources");

    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "My Dropbox");
    assert_eq!(sources[0].source_type, "dropbox");
    assert_eq!(sources[0].check_interval_seconds, 3600);
    assert_eq!(
        sources[0].params.get("access_token"),
        Some(&"sl.test-token".to_string())
    );
    assert_eq!(
        sources[0].params.get("folder"),
        Some(&"/Photos".to_string())
    );

    // The browser is redirected to the sources list, which renders the name.
    let page = s.get("/sources").text().expect("read sources page");
    assert!(page.contains("My Dropbox"), "sources page: {page}");
}

#[test]
fn json_dropbox_save_still_returns_201_json() {
    let s = TestServer::start();

    let response = s.post_json(
        "/api/sources/dropbox",
        r#"{"name":"API Dropbox","access_token":"sl.json","folder":"/J","check_interval_seconds":"900"}"#,
    );

    assert_eq!(response.status(), 201);
    assert!(content_type(&response).starts_with("application/json"));
    let body = response.text().expect("read JSON response");
    assert_eq!(body, r#"{"ok":true}"#);

    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "API Dropbox");
    assert_eq!(sources[0].check_interval_seconds, 900);
}

#[test]
fn dropbox_form_offers_refresh_token_credentials() {
    let s = TestServer::start();

    let page = s.get("/sources/dropbox").text().expect("read dropbox form");
    assert!(
        page.contains("name=\"access_token\""),
        "static token field missing: {page}"
    );
    assert!(
        page.contains("name=\"refresh_token\""),
        "refresh token field missing: {page}"
    );
    assert!(
        page.contains("name=\"app_key\""),
        "app key field missing: {page}"
    );
    assert!(
        page.contains("name=\"app_secret\""),
        "app secret field missing: {page}"
    );
    assert!(
        page.contains("simpler option"),
        "the form must note that a static token is simpler: {page}"
    );
}

#[test]
fn form_dropbox_refresh_credentials_are_staged() {
    let s = TestServer::start();

    let response = s.post_form(
        "/api/sources/dropbox",
        &[
            ("name", "Refresh Dropbox"),
            ("refresh_token", "rt.token"),
            ("app_key", "app-key"),
            ("app_secret", "app-secret"),
            ("folder", "/Photos"),
            ("check_interval_seconds", "3600"),
        ],
    );

    assert_eq!(response.status(), 303);
    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(
        sources[0].params.get("refresh_token"),
        Some(&"rt.token".to_string())
    );
    assert_eq!(
        sources[0].params.get("app_key"),
        Some(&"app-key".to_string())
    );
    assert_eq!(
        sources[0].params.get("app_secret"),
        Some(&"app-secret".to_string())
    );
}

#[test]
fn finish_rejects_partial_dropbox_refresh_credentials() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Partial",
        &[("refresh_token", "rt"), ("app_key", "key")],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 400);
    let body = response.text().expect("read error page");
    assert!(body.contains("incomplete"), "error page: {body}");
    assert!(!s.server.finished());
}

#[test]
fn finish_rejects_mixed_dropbox_credentials() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Mixed",
        &[
            ("access_token", "sl.x"),
            ("refresh_token", "rt"),
            ("app_key", "key"),
            ("app_secret", "secret"),
        ],
    )]);

    let response = s.post_json("/api/finish", "{}");

    assert_eq!(response.status(), 400);
    let body = response.text().expect("read error JSON");
    assert!(body.contains("exactly one"), "error JSON: {body}");
    assert!(!s.server.finished());
}

#[test]
fn finish_succeeds_with_dropbox_refresh_credentials() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Refresh Dropbox",
        &[
            ("refresh_token", "rt"),
            ("app_key", "key"),
            ("app_secret", "secret"),
        ],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 200);
    assert!(s.server.finished());
}

#[test]
fn form_delete_via_post_redirects_and_removes_source() {
    let s = TestServer::start();

    let save = s.post_form(
        "/api/sources/dropbox",
        &[("name", "Delete Me"), ("access_token", "sl.x")],
    );
    assert_eq!(save.status(), 303);
    assert_eq!(s.server.take_sources().len(), 1);

    // The sources page URL-encodes the name in the form action.
    let response = s.post_empty_form("/api/sources/Delete%20Me");
    assert_eq!(response.status(), 303);
    assert_eq!(location(&response), "/sources");
    assert!(s.server.take_sources().is_empty());
}

#[test]
fn delete_api_still_returns_json_and_removes_source() {
    let s = TestServer::start();

    let save = s.post_form(
        "/api/sources/dropbox",
        &[("name", "API Delete"), ("access_token", "sl.y")],
    );
    assert_eq!(save.status(), 303);

    let response = s
        .client
        .delete(s.url("/api/sources/API%20Delete"))
        .basic_auth(USERNAME, Some(PASSWORD))
        .send()
        .expect("DELETE request");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("application/json"));
    assert_eq!(response.text().unwrap(), r#"{"ok":true}"#);
    assert!(s.server.take_sources().is_empty());
}

#[test]
fn sync_button_requests_immediate_sync_for_saved_source() {
    let trigger = Arc::new(SyncTrigger::new());
    let s = TestServer::start_with_sync_trigger(
        vec![staged_source(
            "dropbox",
            "My Source",
            &[("access_token", "sl.x")],
        )],
        trigger.clone(),
    );

    let page = s.get("/sources").text().expect("read sources page");
    assert!(
        page.contains("action=\"/api/sources/My%20Source/sync\""),
        "sync form missing: {page}"
    );
    assert!(
        page.contains(">Sync</button>"),
        "sync button missing: {page}"
    );

    let response = s.post_empty_form("/api/sources/My%20Source/sync");
    assert_eq!(response.status(), 303);
    assert_eq!(location(&response), "/sources");
    assert!(trigger.take("My Source"));

    let response = s.post_json("/api/sources/My%20Source/sync", "{}");
    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("application/json"));
    assert!(
        response.text().unwrap().contains("Sync requested"),
        "JSON response should confirm the request"
    );
    assert!(trigger.take("My Source"));
}

#[test]
fn sync_rejects_unapplied_or_missing_source() {
    let trigger = Arc::new(SyncTrigger::new());
    let s = TestServer::start_with_sync_trigger(
        vec![staged_source(
            "dropbox",
            "My Source",
            &[("access_token", "sl.x")],
        )],
        trigger.clone(),
    );

    assert_eq!(s.post_empty_form("/api/sources/My%20Source").status(), 303);
    let response = s.post_empty_form("/api/sources/My%20Source/sync");
    assert_eq!(response.status(), 400);
    assert!(!trigger.has_pending());

    let response = s.post_json("/api/sources/Nope/sync", "{}");
    assert_eq!(response.status(), 404);

    let save = s.post_form(
        "/api/sources/dropbox",
        &[("name", "New One"), ("access_token", "sl.y")],
    );
    assert_eq!(save.status(), 303);
    let response = s.post_json("/api/sources/New%20One/sync", "{}");
    assert_eq!(response.status(), 400);
    assert!(!trigger.has_pending());
}

#[test]
fn finish_via_form_returns_html_and_sets_finished() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Valid Dropbox",
        &[("access_token", "sl.good")],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read finish page");
    assert!(body.contains("Setup Complete"), "finish page: {body}");
    assert!(s.server.finished());
}

#[test]
fn finish_via_json_returns_json() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Valid Dropbox",
        &[("access_token", "sl.good")],
    )]);

    let response = s.post_json("/api/finish", "{}");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("application/json"));
    let body = response.text().expect("read finish JSON");
    assert!(body.contains(r#""ok":true"#), "finish body: {body}");
    assert!(s.server.finished());
}

#[test]
fn finish_with_save_target_writes_config_and_sets_finished() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let s = TestServer::start_with_config_save(
        vec![staged_source(
            "dropbox",
            "Saved Dropbox",
            &[("access_token", "sl.good"), ("folder", "/Photos")],
        )],
        config_path.clone(),
        base_config(dir.path()),
    );

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    assert!(s.server.finished());

    let saved = Config::from_file(&config_path).expect("saved config should parse");
    assert_eq!(saved.remote_sources.len(), 1);
    assert_eq!(saved.remote_sources[0].name, "Saved Dropbox");
    assert_eq!(
        saved.remote_sources[0].params.get("access_token"),
        Some(&"sl.good".to_string())
    );
}

#[test]
fn finish_save_failure_returns_error_and_leaves_unfinished() {
    let dir = tempfile::tempdir().unwrap();
    // A parent directory that does not exist makes the atomic write fail
    // without depending on file permissions (which root bypasses).
    let config_path = PathBuf::from("/nonexistent-photo-frame-dir/config.toml");
    let s = TestServer::start_with_config_save(
        vec![staged_source(
            "dropbox",
            "Valid Dropbox",
            &[("access_token", "sl.good")],
        )],
        config_path,
        base_config(dir.path()),
    );

    let form = s.post_empty_form("/api/finish");
    assert_eq!(form.status(), 500);
    assert!(
        content_type(&form).starts_with("text/html"),
        "browser save errors must be HTML, got {}",
        content_type(&form)
    );
    let body = form.text().expect("read error page");
    assert!(body.contains("Could not save config"), "error page: {body}");
    assert!(
        !s.server.finished(),
        "a failed save must not stop the server"
    );

    let json = s.post_json("/api/finish", "{}");
    assert_eq!(json.status(), 500);
    assert!(
        content_type(&json).starts_with("application/json"),
        "API save errors must be JSON, got {}",
        content_type(&json)
    );
    let body = json.text().expect("read error JSON");
    assert!(body.contains("Could not save config"), "error JSON: {body}");
    assert!(!s.server.finished());

    // The sources are still staged so the user can retry after fixing the path.
    assert_eq!(s.server.take_sources().len(), 1);
}

#[test]
fn preloaded_sources_appear_in_pages_and_api() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Existing Dropbox",
        &[("access_token", "sl.preseeded")],
    )]);

    let page = s.get("/sources").text().expect("read sources page");
    assert!(page.contains("Existing Dropbox"), "sources page: {page}");

    let dashboard = s.get("/").text().expect("read dashboard");
    assert!(
        dashboard.contains("Existing Dropbox"),
        "dashboard: {dashboard}"
    );

    let response = s.get("/api/sources");
    assert_eq!(response.status(), 200);
    let body = response.text().expect("read sources JSON");
    assert!(body.contains("Existing Dropbox"), "sources JSON: {body}");

    // An existing source can be removed, not just newly added ones.
    let delete = s.post_empty_form("/api/sources/Existing%20Dropbox");
    assert_eq!(delete.status(), 303);
    assert!(s.server.take_sources().is_empty());
}

#[test]
fn finish_form_with_incomplete_google_drive_returns_html_error() {
    let s = TestServer::start_with(vec![staged_source(
        "google_drive",
        "Broken Drive",
        &[("api_key", "AIza-but-no-folder")],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 400);
    assert!(
        content_type(&response).starts_with("text/html"),
        "browser form errors must be HTML, got {}",
        content_type(&response)
    );
    let body = response.text().expect("read error page");
    assert!(body.contains("folder ID"), "error page: {body}");
    assert!(
        !s.server.finished(),
        "a failed validation must not stop the server"
    );
}

#[test]
fn finish_json_with_incomplete_source_returns_json_error() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "No Token",
        &[("folder", "/Photos")],
    )]);

    let response = s.post_json("/api/finish", "{}");

    assert_eq!(response.status(), 400);
    assert!(
        content_type(&response).starts_with("application/json"),
        "API errors must be JSON, got {}",
        content_type(&response)
    );
    let body = response.text().expect("read error JSON");
    assert!(body.contains("access token"), "error JSON: {body}");
    assert!(!s.server.finished());

    // The invalid source is still staged so the user can fix it.
    assert_eq!(s.server.take_sources().len(), 1);
}

#[test]
fn finish_with_duplicate_names_returns_error() {
    let s = TestServer::start_with(vec![
        staged_source("dropbox", "Dupe", &[("access_token", "sl.a")]),
        staged_source("dropbox", " Dupe ", &[("access_token", "sl.b")]),
    ]);

    let response = s.post_json("/api/finish", "{}");
    assert_eq!(response.status(), 400);
    let body = response.text().unwrap();
    assert!(body.contains("more than once"), "error JSON: {body}");
    assert!(!s.server.finished());
}

#[test]
fn finish_with_valid_preloaded_source_succeeds() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Valid Dropbox",
        &[("access_token", "sl.good")],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    assert!(s.server.finished());
    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "Valid Dropbox");
}

#[test]
fn status_includes_staged_sources_and_sync_file() {
    let dir = tempfile::tempdir().unwrap();
    let status_path = dir.path().join("sync-status.json");
    std::fs::write(
        &status_path,
        r#"{"sources":{"My Dropbox":{"last_sync":123,"last_attempt":120,"state":"ok","error":null}}}"#,
    )
    .unwrap();

    let s = TestServer::start_with_status(
        vec![staged_source(
            "dropbox",
            "My Dropbox",
            &[("access_token", "sl.x")],
        )],
        Some(status_path),
    );

    let response = s.get("/api/status");
    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("application/json"));

    let body: serde_json::Value =
        serde_json::from_str(&response.text().expect("read status")).expect("valid status JSON");
    assert_eq!(body["count"], 1);
    assert_eq!(body["sources"][0]["name"], "My Dropbox");
    assert_eq!(body["sync"]["sources"]["My Dropbox"]["last_sync"], 123);
    assert_eq!(body["sync"]["sources"]["My Dropbox"]["state"], "ok");
}

#[test]
fn status_without_sync_file_returns_empty_sync_object() {
    let s = TestServer::start();

    let body: serde_json::Value =
        serde_json::from_str(&s.get("/api/status").text().expect("read status"))
            .expect("valid status JSON");
    assert_eq!(body["sync"], serde_json::json!({}));
    assert_eq!(body["count"], 0);
}

#[test]
fn sources_page_shows_last_refresh_and_errors_without_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let status_path = dir.path().join("sync-status.json");
    std::fs::write(
        &status_path,
        r#"{
            "sources": {
                "Good": {"last_sync": 1609459100, "last_attempt": 1609459200, "state": "ok", "error": null},
                "Bad": {"last_sync": null, "last_attempt": 1609459200, "state": "error", "error": "network down"}
            }
        }"#,
    )
    .unwrap();

    let s = TestServer::start_with_status(
        vec![
            staged_source("dropbox", "Good", &[("access_token", "sl.good-secret")]),
            staged_source("dropbox", "Bad", &[("access_token", "sl.bad-secret")]),
            staged_source("dropbox", "Never", &[("access_token", "sl.never-secret")]),
        ],
        Some(status_path),
    );

    let page = s.get("/sources").text().expect("read sources page");
    assert!(
        page.contains("Last refreshed: 2021-01-01T00:00:00Z"),
        "good source should show UTC refresh time: {page}"
    );
    assert!(
        page.contains("Last refreshed: 2021-01-01T00:00:00Z (error: network down)"),
        "failed source should show its error: {page}"
    );
    assert!(
        page.contains("Last refreshed: Never"),
        "unsynced source should show Never: {page}"
    );
    for secret in ["sl.good-secret", "sl.bad-secret", "sl.never-secret"] {
        assert!(
            !page.contains(secret),
            "sources page leaked {secret}: {page}"
        );
    }

    let dashboard = s.get("/").text().expect("read dashboard");
    assert!(
        dashboard.contains("Last refreshed: 2021-01-01T00:00:00Z (error: network down)"),
        "dashboard source cards should show refresh info: {dashboard}"
    );
}

#[test]
fn sources_page_handles_missing_or_malformed_sync_status() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-status.json");
    let s = TestServer::start_with_status(
        vec![staged_source(
            "dropbox",
            "My Dropbox",
            &[("access_token", "sl.secret")],
        )],
        Some(missing),
    );
    let response = s.get("/sources");
    assert_eq!(response.status(), 200);
    let page = response.text().expect("read sources page");
    assert!(page.contains("My Dropbox"), "sources page: {page}");
    assert!(page.contains("Last refreshed: Never"), "page: {page}");
    drop(s);

    let malformed = dir.path().join("sync-status.json");
    std::fs::write(&malformed, "not json").unwrap();
    let s = TestServer::start_with_status(
        vec![staged_source(
            "dropbox",
            "My Dropbox",
            &[("access_token", "sl.secret")],
        )],
        Some(malformed),
    );
    let response = s.get("/sources");
    assert_eq!(response.status(), 200);
    let page = response.text().expect("read sources page");
    assert!(page.contains("Last refreshed: Never"), "page: {page}");
    assert!(!page.contains("sl.secret"), "page leaked secret: {page}");
}

#[test]
fn api_responses_redact_source_secrets() {
    let s = TestServer::start_with(vec![
        staged_source(
            "dropbox",
            "My Dropbox",
            &[("access_token", "sl.secret"), ("folder", "/Photos")],
        ),
        staged_source(
            "google_drive",
            "My Drive",
            &[("folder_id", "f1"), ("api_key", "AIza-secret")],
        ),
    ]);

    let sources: serde_json::Value =
        serde_json::from_str(&s.get("/api/sources").text().expect("read sources"))
            .expect("valid sources JSON");
    assert_eq!(sources[0]["access_token"], "***");
    assert_eq!(sources[0]["folder"], "/Photos");
    assert_eq!(sources[1]["api_key"], "***");
    assert_eq!(sources[1]["folder_id"], "f1");

    let status: serde_json::Value =
        serde_json::from_str(&s.get("/api/status").text().expect("read status"))
            .expect("valid status JSON");
    assert_eq!(status["sources"][0]["access_token"], "***");
    assert_eq!(status["sources"][1]["api_key"], "***");
    assert_eq!(status["configured_sources"][0], "My Dropbox");

    // The staged values keep the real secrets for the scheduler and the
    // config file.
    let staged = s.server.take_sources();
    assert_eq!(
        staged[0].params.get("access_token"),
        Some(&"sl.secret".to_string())
    );
    assert_eq!(
        staged[1].params.get("api_key"),
        Some(&"AIza-secret".to_string())
    );
}

/// Shape-only service-account key used by the admin tests. The private key is
/// not a real PEM because saving a source never signs anything.
fn service_account_json() -> String {
    r#"{"type":"service_account","project_id":"test-project","private_key_id":"key-id","private_key":"-----BEGIN PRIVATE KEY-----\nfake\n-----END PRIVATE KEY-----","client_email":"frame@test-project.iam.gserviceaccount.com","token_uri":"https://oauth2.googleapis.com/token"}"#.to_string()
}

#[test]
fn home_page_with_no_sources_shows_welcome_guidance() {
    let s = TestServer::start();

    let page = s.get("/").text().expect("read home page");
    assert!(
        page.contains("Welcome to the Photo Frame Manager."),
        "home page must welcome a first-time user: {page}"
    );
    assert!(
        page.contains("go to the Sources tab and add one"),
        "home page must point to the Sources tab: {page}"
    );
    assert!(
        !page.contains("0 source(s) configured"),
        "home page must not show a zero-source count: {page}"
    );
    assert!(
        !page.contains("Finish Setup"),
        "home page must not have a Finish Setup button: {page}"
    );
    assert!(
        !page.contains("action=\"/api/finish\""),
        "home page must not post directly to finish: {page}"
    );
    assert!(
        page.contains("apply them on the Finish tab"),
        "home page must explain that changes are applied on the Finish tab: {page}"
    );
}

#[test]
fn navigation_has_home_sources_and_finish_tabs_only() {
    let s = TestServer::start();

    let home = s.get("/").text().expect("read home page");
    assert!(
        !home.contains(">Add</a>"),
        "home navigation must not have an Add tab: {home}"
    );
    assert!(
        !home.contains("href=\"/sources/add\""),
        "home page should not link to the add page: {home}"
    );
    let home_pos = home.find("href=\"/\"").expect("home nav link");
    let sources_pos = home.find("href=\"/sources\"").expect("sources nav link");
    let finish_pos = home.find("href=\"/finish\"").expect("finish nav link");
    assert!(
        home_pos < sources_pos && sources_pos < finish_pos,
        "Finish tab must come after Sources: {home}"
    );

    let sources = s.get("/sources").text().expect("read sources page");
    assert!(
        !sources.contains(">Add</a>"),
        "sources navigation must not have an Add tab: {sources}"
    );
    assert!(
        sources.contains("<a href=\"/sources/add\" class=\"btn\">+ Add Source</a>"),
        "sources page must keep its + Add Source link: {sources}"
    );
    assert!(
        !sources.contains("action=\"/api/finish\""),
        "sources page must not have its own Finish Setup button: {sources}"
    );
}

#[test]
fn finish_rejects_an_empty_source_list() {
    let s = TestServer::start();

    let form = s.post_empty_form("/api/finish");
    assert_eq!(form.status(), 400);
    assert!(content_type(&form).starts_with("text/html"));
    let body = form.text().expect("read empty-list error page");
    assert!(body.contains("at least one"), "error page: {body}");
    assert!(!s.server.finished());

    let json = s.post_json("/api/finish", "{}");
    assert_eq!(json.status(), 400);
    assert!(content_type(&json).starts_with("application/json"));
    let body = json.text().expect("read empty-list error JSON");
    assert!(body.contains("at least one"), "error JSON: {body}");
    assert!(!s.server.finished());
}

#[test]
fn finish_tab_starts_with_no_pending_changes() {
    let s = TestServer::start();

    let home = s.get("/").text().expect("read home page");
    assert!(
        !home.contains("class=\"toast\""),
        "toast must not appear before the user changes config: {home}"
    );

    let response = s.get("/finish");
    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    let page = response.text().expect("read finish page");
    assert!(
        page.contains("There are no pending changes."),
        "finish page: {page}"
    );
    assert!(
        page.contains("action=\"/api/finish\""),
        "finish page must have an apply form: {page}"
    );
    assert!(
        page.contains("action=\"/api/revert\""),
        "finish page must have a revert form: {page}"
    );
    assert!(
        page.contains("class=\"active\">Finish</a>"),
        "Finish nav tab must be active: {page}"
    );
}

#[test]
fn staging_changes_shows_toast_and_finish_summary() {
    let s = TestServer::start();

    let save = s.post_form(
        "/api/sources/dropbox",
        &[
            ("name", "My Dropbox"),
            ("access_token", "sl.x"),
            ("check_interval_seconds", "3600"),
        ],
    );
    assert_eq!(save.status(), 303);

    for path in ["/", "/sources"] {
        let page = s.get(path).text().expect("read page with toast");
        assert!(
            page.contains("class=\"toast\""),
            "{path} must show the pending-changes toast: {page}"
        );
        assert!(
            page.contains("not saved yet"),
            "{path} toast must say changes are not saved yet: {page}"
        );
    }

    let page = s.get("/finish").text().expect("read finish page");
    assert!(
        page.contains("Changes Not Yet Applied"),
        "finish page must explain changes are not applied: {page}"
    );
    assert!(
        page.contains("<strong>Add</strong> My Dropbox"),
        "finish page must summarize the addition: {page}"
    );
    assert!(
        page.contains("Apply Changes"),
        "finish page must offer Apply Changes: {page}"
    );
    assert!(
        page.contains("Revert Changes"),
        "finish page must offer Revert Changes: {page}"
    );

    // Removing the only staged source returns to the saved state, so the
    // pending indicator goes away again.
    let delete = s.post_empty_form("/api/sources/My%20Dropbox");
    assert_eq!(delete.status(), 303);
    let home = s.get("/").text().expect("read home page after delete");
    assert!(
        !home.contains("class=\"toast\""),
        "toast must clear when changes return to the saved state: {home}"
    );
    let page = s
        .get("/finish")
        .text()
        .expect("read finish page after delete");
    assert!(
        page.contains("There are no pending changes."),
        "finish page should have no changes after delete: {page}"
    );
}

#[test]
fn finish_page_summarizes_updates_and_removals() {
    let s = TestServer::start_with(vec![
        staged_source("dropbox", "Keep", &[("access_token", "sl.old")]),
        staged_source("dropbox", "Remove Me", &[("access_token", "sl.x")]),
    ]);

    let update = s.post_form(
        "/api/sources/dropbox",
        &[
            ("name", "Keep"),
            ("access_token", "sl.new"),
            ("check_interval_seconds", "7200"),
        ],
    );
    assert_eq!(update.status(), 303);
    let delete = s.post_empty_form("/api/sources/Remove%20Me");
    assert_eq!(delete.status(), 303);

    let page = s.get("/finish").text().expect("read finish page");
    assert!(
        page.contains("<strong>Update</strong> Keep"),
        "finish page must summarize the update: {page}"
    );
    assert!(
        page.contains("<strong>Remove</strong> Remove Me"),
        "finish page must summarize the removal: {page}"
    );
    assert!(
        page.contains("Sources After Applying"),
        "finish page must show the resulting sources: {page}"
    );
    assert!(
        !page.contains("<li>Remove Me"),
        "removed source must not appear in the resulting source list: {page}"
    );
}

#[test]
fn revert_restores_saved_sources_and_clears_pending_changes() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Saved",
        &[("access_token", "sl.saved")],
    )]);

    let save = s.post_form(
        "/api/sources/dropbox",
        &[("name", "Added"), ("access_token", "sl.added")],
    );
    assert_eq!(save.status(), 303);
    assert_eq!(s.server.take_sources().len(), 2);

    let revert = s.post_empty_form("/api/revert");
    assert_eq!(revert.status(), 303);
    assert_eq!(location(&revert), "/finish");

    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "Saved");
    let home = s.get("/").text().expect("read home page after revert");
    assert!(
        !home.contains("class=\"toast\""),
        "toast must clear after revert: {home}"
    );

    // The JSON API can revert too.
    let save = s.post_form(
        "/api/sources/dropbox",
        &[("name", "Added Again"), ("access_token", "sl.added")],
    );
    assert_eq!(save.status(), 303);
    let revert = s.post_json("/api/revert", "{}");
    assert_eq!(revert.status(), 200);
    assert!(content_type(&revert).starts_with("application/json"));
    assert_eq!(s.server.take_sources().len(), 1);
}

#[test]
fn finish_page_blocks_applying_when_all_sources_are_removed() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Only Source",
        &[("access_token", "sl.x")],
    )]);

    let delete = s.post_empty_form("/api/sources/Only%20Source");
    assert_eq!(delete.status(), 303);

    let page = s.get("/finish").text().expect("read finish page");
    assert!(
        page.contains("No sources would remain"),
        "finish page must warn that no sources remain: {page}"
    );
    assert!(
        page.contains("Add at least one source"),
        "finish page must explain how to fix it: {page}"
    );
    assert!(
        page.contains("<button disabled>Apply Changes</button>"),
        "Apply Changes must be disabled with no sources: {page}"
    );

    let finish = s.post_empty_form("/api/finish");
    assert_eq!(finish.status(), 400);
    assert!(!s.server.finished());
}

#[test]
fn add_source_page_links_the_service_account_form() {
    let s = TestServer::start();

    let page = s.get("/sources/add").text().expect("read add page");
    assert!(
        page.contains("Google Drive (Private, Service Account)"),
        "add page: {page}"
    );
    assert!(
        page.contains("/sources/google-drive-service-account"),
        "add page must link the service-account form: {page}"
    );
    assert!(
        !page.contains("/sources/google-drive-oauth"),
        "the old OAuth link must be gone: {page}"
    );
    assert!(
        page.contains("<a href=\"/sources/dropbox\""),
        "add page must link the Dropbox form: {page}"
    );
    assert!(
        page.contains("<a href=\"/sources/google-drive\""),
        "add page must link the public Google Drive form: {page}"
    );
    assert!(
        page.contains("<a href=\"/sources/google-photos\""),
        "add page must link the Google Photos form: {page}"
    );
}

#[test]
fn google_photos_form_and_save_stage_source() {
    let s = TestServer::start();

    let page = s.get("/sources/google-photos").text().expect("read form");
    assert!(page.contains("Google Photos"), "form page: {page}");
    assert!(
        page.contains("name=\"share_url\""),
        "form must ask for the share link: {page}"
    );
    assert!(
        page.contains("No sign-in or API key"),
        "form must explain no auth is required: {page}"
    );

    let response = s.post_form(
        "/api/sources/google-photos",
        &[
            ("name", "Family Album"),
            ("share_url", "https://photos.app.goo.gl/RRmoy7iwoJUxorei7"),
            ("check_interval_seconds", "43200"),
        ],
    );
    assert_eq!(response.status(), 303);
    assert_eq!(location(&response), "/sources");

    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "Family Album");
    assert_eq!(sources[0].source_type, "google_photos");
    assert_eq!(sources[0].check_interval_seconds, 43200);
    assert_eq!(
        sources[0].params.get("share_url").map(String::as_str),
        Some("https://photos.app.goo.gl/RRmoy7iwoJUxorei7")
    );
}

#[test]
fn google_photos_save_rejects_invalid_share_link() {
    let s = TestServer::start();

    let response = s.post_form(
        "/api/sources/google-photos",
        &[
            ("name", "Bad Album"),
            ("share_url", "https://example.com/not-google-photos"),
        ],
    );
    assert_eq!(response.status(), 400);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read error page");
    assert!(body.contains("photos.google.com"), "error page: {body}");
    assert!(s.server.take_sources().is_empty());

    let json = s.post_json(
        "/api/sources/google-photos",
        r#"{"name":"Bad Album","share_url":"not a url"}"#,
    );
    assert_eq!(json.status(), 400);
    assert!(content_type(&json).starts_with("application/json"));
    assert!(s.server.take_sources().is_empty());
}

#[test]
fn finish_rejects_a_google_photos_source_without_share_link() {
    let s = TestServer::start_with(vec![staged_source("google_photos", "Broken Album", &[])]);

    let response = s.post_empty_form("/api/finish");
    assert_eq!(response.status(), 400);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read error page");
    assert!(body.contains("share link"), "error page: {body}");
    assert!(!s.server.finished());
}

#[test]
fn service_account_form_renders_setup_instructions() {
    let s = TestServer::start();

    let response = s.get("/sources/google-drive-service-account");
    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    let page = response.text().expect("read service-account form");

    assert!(page.contains("Service Account"), "form page: {page}");
    assert!(
        page.contains("name=\"service_account_json\""),
        "form must have a JSON textarea: {page}"
    );
    assert!(
        page.contains("name=\"folder_id\""),
        "form must ask for a folder ID: {page}"
    );
    assert!(
        page.contains("Enable the <b>Google Drive API</b>"),
        "form must explain enabling the Drive API: {page}"
    );
    assert!(
        page.contains("Viewer"),
        "form must explain sharing the folder as Viewer: {page}"
    );
    assert!(
        page.contains("cannot own"),
        "form must note that a service account cannot own files: {page}"
    );
}

#[test]
fn form_service_account_save_redirects_and_stages_source() {
    let s = TestServer::start();
    let key = service_account_json();

    let response = s.post_form(
        "/api/sources/google-drive",
        &[
            ("name", "Family Drive"),
            ("folder_id", "folder-123"),
            ("check_interval_seconds", "7200"),
            ("service_account_json", &key),
        ],
    );

    assert_eq!(response.status(), 303);
    assert_eq!(location(&response), "/sources");

    let sources = s.server.take_sources();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name, "Family Drive");
    assert_eq!(sources[0].source_type, "google_drive");
    assert_eq!(sources[0].check_interval_seconds, 7200);
    assert_eq!(
        sources[0].params.get("service_account_json"),
        Some(&key),
        "the full JSON key must be staged for the scheduler"
    );
    assert_eq!(
        sources[0].params.get("folder_id"),
        Some(&"folder-123".to_string())
    );

    let page = s.get("/sources").text().expect("read sources page");
    assert!(page.contains("Family Drive"), "sources page: {page}");
}

#[test]
fn form_service_account_save_rejects_malformed_json_with_html_error() {
    let s = TestServer::start();

    let response = s.post_form(
        "/api/sources/google-drive",
        &[
            ("name", "Broken Drive"),
            ("folder_id", "folder-123"),
            ("service_account_json", "{not json"),
        ],
    );

    assert_eq!(response.status(), 400);
    assert!(
        content_type(&response).starts_with("text/html"),
        "browser form errors must be HTML, got {}",
        content_type(&response)
    );
    let body = response.text().expect("read error page");
    assert!(body.contains("not valid JSON"), "error page: {body}");
    assert!(
        s.server.take_sources().is_empty(),
        "a malformed key must not be staged"
    );
}

#[test]
fn form_service_account_save_rejects_missing_fields_with_html_error() {
    let s = TestServer::start();

    let missing_email =
        r#"{"private_key":"-----BEGIN PRIVATE KEY-----\nfake\n-----END PRIVATE KEY-----"}"#;
    let response = s.post_form(
        "/api/sources/google-drive",
        &[
            ("name", "No Email"),
            ("folder_id", "folder-123"),
            ("service_account_json", missing_email),
        ],
    );

    assert_eq!(response.status(), 400);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read error page");
    assert!(body.contains("client_email"), "error page: {body}");
    assert!(
        !body.contains("BEGIN PRIVATE KEY"),
        "error page leaks the key: {body}"
    );
    assert!(s.server.take_sources().is_empty());
}

#[test]
fn finish_succeeds_with_a_valid_service_account_source() {
    let s = TestServer::start_with(vec![staged_source(
        "google_drive",
        "Family Drive",
        &[
            ("folder_id", "folder-123"),
            ("service_account_json", &service_account_json()),
        ],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 200);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read finish page");
    assert!(body.contains("Setup Complete"), "finish page: {body}");
    assert!(s.server.finished());
    assert_eq!(s.server.take_sources().len(), 1);
}

#[test]
fn finish_rejects_a_malformed_service_account_key_with_html_error() {
    let s = TestServer::start_with(vec![staged_source(
        "google_drive",
        "Broken Drive",
        &[("folder_id", "folder-123"), ("service_account_json", "{}")],
    )]);

    let response = s.post_empty_form("/api/finish");

    assert_eq!(response.status(), 400);
    assert!(content_type(&response).starts_with("text/html"));
    let body = response.text().expect("read error page");
    assert!(body.contains("client_email"), "error page: {body}");
    assert!(!s.server.finished());
}

#[test]
fn oauth_callback_route_is_gone_and_requires_auth() {
    let s = TestServer::start();

    // The callback used to be the one unauthenticated route.
    let anonymous = s
        .client
        .get(s.url("/oauth/google/callback?code=abc"))
        .send()
        .expect("unauthenticated OAuth GET");
    assert_eq!(anonymous.status(), 401);

    let authenticated = s.get("/oauth/google/callback?code=abc");
    assert_eq!(authenticated.status(), 404);
}

#[test]
fn client_read_errors_do_not_stop_the_admin_server() {
    let s = TestServer::start();

    // Send an incomplete HTTP request and half-close. tiny_http's per-client
    // reader sees EOF before the terminating blank line and reports a
    // `ReadError::ReadIoError(Unexpected EOF)` to the server loop.
    let mut stream = TcpStream::connect(("127.0.0.1", s.port)).expect("connect raw client");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .expect("write partial request");
    stream.flush().expect("flush partial request");
    stream.shutdown(Shutdown::Write).expect("half-close client");

    // Reading to EOF drains tiny_http's 400 response and waits until its
    // client task has dropped the connection. That task queues the ReadError
    // before dropping the socket, so the error is already in the server queue
    // when this returns.
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read client error response");
    assert!(
        String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400"),
        "expected tiny_http to reject the partial request: {}",
        String::from_utf8_lossy(&response)
    );
    drop(stream);

    // The authenticated request is queued after the read error. If the error
    // killed the server loop, this fails to connect or hangs until timeout.
    let status = s.get("/api/status");
    assert_eq!(status.status(), 200);

    // The server thread must still be running for subsequent requests.
    assert!(
        !s.handle.as_ref().expect("server handle").is_finished(),
        "a client read error must not stop the admin server"
    );
    let page = s.get("/sources").text().expect("read sources page");
    assert!(
        page.contains("Sources"),
        "server should still serve pages: {page}"
    );
}

#[test]
fn oversized_request_body_returns_413_without_staging() {
    let s = TestServer::start();
    let oversized = "x".repeat(MAX_BODY_BYTES + 1);

    let json = s
        .client
        .post(s.url("/api/sources/dropbox"))
        .basic_auth(USERNAME, Some(PASSWORD))
        .header("Content-Type", "application/json")
        .body(oversized.clone())
        .send()
        .expect("oversized JSON POST");
    assert_eq!(json.status(), 413);
    assert!(
        content_type(&json).starts_with("application/json"),
        "API errors must be JSON, got {}",
        content_type(&json)
    );
    let body = json.text().expect("read oversized JSON error");
    assert!(body.contains("exceeds"), "error JSON: {body}");

    let form = s
        .client
        .post(s.url("/api/sources/dropbox"))
        .basic_auth(USERNAME, Some(PASSWORD))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("name=Big&access_token={oversized}"))
        .send()
        .expect("oversized form POST");
    assert_eq!(form.status(), 413);
    assert!(
        content_type(&form).starts_with("text/html"),
        "form errors must be HTML, got {}",
        content_type(&form)
    );

    assert!(
        s.server.take_sources().is_empty(),
        "oversized bodies must not stage a source"
    );
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(
        !s.handle.as_ref().expect("server handle").is_finished(),
        "an oversized body must not stop the admin server"
    );
}

#[test]
fn invalid_utf8_body_returns_400_without_staging() {
    let s = TestServer::start();

    let response = s
        .client
        .post(s.url("/api/sources/dropbox"))
        .basic_auth(USERNAME, Some(PASSWORD))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(vec![b'n', b'a', b'm', b'e', b'=', 0xff, 0xfe])
        .send()
        .expect("invalid UTF-8 form POST");

    assert_eq!(response.status(), 400);
    assert!(
        content_type(&response).starts_with("text/html"),
        "form errors must be HTML, got {}",
        content_type(&response)
    );
    let body = response.text().expect("read invalid UTF-8 error");
    assert!(body.contains("UTF-8"), "error page: {body}");
    assert!(
        s.server.take_sources().is_empty(),
        "an invalid UTF-8 body must not stage a source"
    );
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(!s.handle.as_ref().expect("server handle").is_finished());
}

#[test]
fn malformed_json_body_returns_400_without_staging() {
    let s = TestServer::start();

    let response = s.post_json(
        "/api/sources/dropbox",
        r#"{"name":"Broken","access_token":"#,
    );

    assert_eq!(response.status(), 400);
    assert!(
        content_type(&response).starts_with("application/json"),
        "API errors must be JSON, got {}",
        content_type(&response)
    );
    let body = response.text().expect("read malformed JSON error");
    assert!(body.contains("Invalid form data"), "error JSON: {body}");
    assert!(s.server.take_sources().is_empty());
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(!s.handle.as_ref().expect("server handle").is_finished());
}

#[test]
fn invalid_content_length_returns_400_without_staging() {
    let s = TestServer::start();
    let request = format!(
        "POST /api/sources/dropbox HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: {auth}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: not-a-number\r\n\
         Connection: close\r\n\
         \r\n\
         name=bad&access_token=sl.x",
        port = s.port,
        auth = BASIC_AUTH
    );
    let response = raw_exchange(s.port, request.as_bytes());

    assert!(
        response.starts_with("HTTP/1.1 400"),
        "expected 400 for invalid Content-Length: {response}"
    );
    assert!(s.server.take_sources().is_empty());
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(!s.handle.as_ref().expect("server handle").is_finished());
}

#[test]
fn truncated_body_returns_400_without_staging() {
    let s = TestServer::start();

    // Content-Length > 1024 makes tiny_http stream from the socket rather than
    // buffering the body up front. Send only a prefix, then half-close. Before
    // the fix this prefix parsed as a valid form and staged a tokenless source.
    let request = format!(
        "POST /api/sources/dropbox HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: {auth}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: 1025\r\n\
         Connection: close\r\n\
         \r\n\
         name=truncated&access_token=sl.x",
        port = s.port,
        auth = BASIC_AUTH
    );
    let response = raw_exchange(s.port, request.as_bytes());

    assert!(
        response.starts_with("HTTP/1.1 400"),
        "expected 400 for truncated body: {response}"
    );
    assert!(
        s.server.take_sources().is_empty(),
        "a truncated body must not stage a source"
    );
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(
        !s.handle.as_ref().expect("server handle").is_finished(),
        "a truncated body must not stop the admin server"
    );
}

#[test]
fn chunked_request_body_is_rejected_without_staging() {
    let s = TestServer::start();

    let request = format!(
        "POST /api/sources/dropbox HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: {auth}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\
         \r\n\
         0\r\n\r\n",
        port = s.port,
        auth = BASIC_AUTH
    );
    let response = raw_exchange(s.port, request.as_bytes());

    assert!(
        response.starts_with("HTTP/1.1 400"),
        "expected 400 for unsupported chunked body: {response}"
    );
    assert!(
        s.server.take_sources().is_empty(),
        "a chunked body must not stage a source"
    );
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(!s.handle.as_ref().expect("server handle").is_finished());
}

#[test]
fn malformed_url_percent_encoding_does_not_stop_the_server() {
    let s = TestServer::start_with(vec![staged_source(
        "dropbox",
        "Keep Me",
        &[("access_token", "sl.x")],
    )]);

    let request = format!(
        "DELETE /api/sources/%ZZ%FF%2 HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: {auth}\r\n\
         Connection: close\r\n\
         \r\n",
        port = s.port,
        auth = BASIC_AUTH
    );
    let response = raw_exchange(s.port, request.as_bytes());

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "malformed percent encoding should still get a response: {response}"
    );
    assert_eq!(
        s.server.take_sources().len(),
        1,
        "malformed path encoding must not delete an unrelated source"
    );
    assert_eq!(s.get("/api/status").status(), 200);
    assert!(
        !s.handle.as_ref().expect("server handle").is_finished(),
        "malformed URL encoding must not stop the admin server"
    );
}

#[test]
fn client_disconnects_before_reading_response_do_not_stop_the_server() {
    let s = TestServer::start();
    let request = format!(
        "GET /api/status HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: {auth}\r\n\
         Connection: close\r\n\
         \r\n",
        port = s.port,
        auth = BASIC_AUTH
    );

    for _ in 0..10 {
        let mut stream = TcpStream::connect(("127.0.0.1", s.port)).expect("connect raw client");
        stream
            .write_all(request.as_bytes())
            .expect("write raw request");
        stream.flush().expect("flush raw request");
        // Drop without reading the response.
        drop(stream);
    }

    assert_eq!(s.get("/api/status").status(), 200);
    assert!(
        !s.handle.as_ref().expect("server handle").is_finished(),
        "clients closing before reading responses must not stop the admin server"
    );
}

#[test]
fn unauthenticated_requests_are_rejected() {
    let s = TestServer::start();

    let get = s
        .client
        .get(s.url("/"))
        .send()
        .expect("unauthenticated GET");
    assert_eq!(get.status(), 401);
    assert!(
        get.headers().get("WWW-Authenticate").is_some(),
        "401 must advertise basic auth so browsers prompt for credentials"
    );

    let post = s
        .client
        .post(s.url("/api/sources/dropbox"))
        .form(&[("name", "Sneaky"), ("access_token", "sl.x")])
        .send()
        .expect("unauthenticated form POST");
    assert_eq!(post.status(), 401);
    assert!(
        s.server.take_sources().is_empty(),
        "unauthenticated request must not stage a source"
    );
}

/// Create placeholder photo files and index records with explicit sources.
fn write_photo_index(photos_dir: &std::path::Path, entries: &[(&str, u64, &str)]) -> Vec<PathBuf> {
    std::fs::create_dir_all(photos_dir).unwrap();
    let meta = index::IndexMetadata {
        start_line: 0,
        valid_count: 0,
    };
    let mut writer = index::IndexWriter::open(photos_dir, meta).unwrap();
    let mut paths = Vec::new();
    for (seq, (name, hash, source)) in entries.iter().enumerate() {
        let path = photos_dir.join(format!("{seq:05}_{name}"));
        std::fs::write(&path, b"photo").unwrap();
        writer
            .append(&path.to_string_lossy(), name, *hash, source)
            .unwrap();
        writer.sync_metadata().unwrap();
        paths.push(path);
    }
    paths
}

#[test]
fn usb_source_always_appears_and_shows_instructions_when_empty() {
    let s = TestServer::start();

    let page = s.get("/sources").text().expect("read sources page");
    assert!(
        page.contains("<h2>USB</h2>"),
        "sources must show USB: {page}"
    );
    assert!(page.contains("Type: USB"), "sources must label USB: {page}");
    assert!(
        page.contains("Not setup"),
        "sources must mark USB not setup when empty: {page}"
    );
    assert!(
        page.contains("0 photo(s) imported from USB"),
        "sources must show the USB photo count: {page}"
    );
    assert!(
        page.contains("insert a USB drive"),
        "sources must explain how to add USB photos: {page}"
    );

    let home = s.get("/").text().expect("read home page");
    assert!(
        !home.contains("<h2>USB</h2>"),
        "home page must not repeat the USB section: {home}"
    );

    let status: serde_json::Value =
        serde_json::from_str(&s.get("/api/status").text().expect("read status"))
            .expect("valid status JSON");
    assert_eq!(status["usb"]["active"], false);
    assert_eq!(status["usb"]["photo_count"], 0);
}

#[test]
fn usb_source_shows_photo_count_when_active() {
    let dir = tempfile::tempdir().unwrap();
    let photos_dir = dir.path().join("photos");
    write_photo_index(
        &photos_dir,
        &[
            ("one.jpg", 1, index::USB_SOURCE),
            ("two.jpg", 2, "My Dropbox"),
        ],
    );
    let dedup = Arc::new(Mutex::new(HashSet::from([1, 2])));
    let s = TestServer::start_with_library(Vec::new(), photos_dir, dedup);

    let page = s.get("/sources").text().expect("read sources page");
    assert!(
        page.contains("Active"),
        "sources must mark an active USB source: {page}"
    );
    assert!(
        page.contains("1 photo(s) imported from USB"),
        "sources must show the USB photo count: {page}"
    );
    assert!(
        !page.contains("Not setup"),
        "sources must not mark an active USB source not setup: {page}"
    );

    let home = s.get("/").text().expect("read home page");
    assert!(
        !home.contains("<h2>USB</h2>"),
        "home page must not repeat the USB section: {home}"
    );

    let status: serde_json::Value =
        serde_json::from_str(&s.get("/api/status").text().expect("read status"))
            .expect("valid status JSON");
    assert_eq!(status["usb"]["active"], true);
    assert_eq!(status["usb"]["photo_count"], 1);
}

#[test]
fn usb_only_frame_can_finish_setup() {
    let dir = tempfile::tempdir().unwrap();
    let photos_dir = dir.path().join("photos");
    write_photo_index(&photos_dir, &[("from-usb.jpg", 7, index::USB_SOURCE)]);
    let dedup = Arc::new(Mutex::new(HashSet::from([7])));
    let s = TestServer::start_with_library(Vec::new(), photos_dir, dedup);

    let page = s.get("/finish").text().expect("read finish page");
    assert!(
        page.contains("Sources After Applying"),
        "finish page lists active sources: {page}"
    );
    assert!(
        page.contains("USB"),
        "finish page must list the active USB source: {page}"
    );
    assert!(
        !page.contains("No sources would remain"),
        "an active USB source counts as a source: {page}"
    );
    assert!(
        !page.contains("disabled>Finish Setup"),
        "Finish Setup must be enabled when USB photos exist: {page}"
    );

    let response = s.post_empty_form("/api/finish");
    assert_eq!(response.status(), 200);
    assert!(s.server.finished());
}

#[test]
fn finishing_rejects_empty_remote_sources_when_usb_is_not_setup() {
    let dir = tempfile::tempdir().unwrap();
    let photos_dir = dir.path().join("photos");
    std::fs::create_dir_all(&photos_dir).unwrap();
    let dedup = Arc::new(Mutex::new(HashSet::new()));
    let s = TestServer::start_with_library(Vec::new(), photos_dir, dedup);

    let page = s.get("/finish").text().expect("read finish page");
    assert!(page.contains("No sources would remain"), "{page}");
    assert!(
        page.contains("<button disabled>Finish Setup</button>"),
        "Finish Setup must be disabled with no active sources: {page}"
    );
    let response = s.post_empty_form("/api/finish");
    assert_eq!(response.status(), 400);
    assert!(!s.server.finished());
}

#[test]
fn applying_a_removed_source_deletes_only_its_photos() {
    let dir = tempfile::tempdir().unwrap();
    let photos_dir = dir.path().join("photos");
    let paths = write_photo_index(
        &photos_dir,
        &[
            ("usb.jpg", 11, index::USB_SOURCE),
            ("dropbox.jpg", 22, "Dropbox"),
            ("keep.jpg", 33, "Keep"),
        ],
    );
    let dedup = Arc::new(Mutex::new(HashSet::from([11, 22, 33])));
    let s = TestServer::start_with_library(
        vec![
            staged_source("dropbox", "Dropbox", &[("access_token", "sl.x")]),
            staged_source("dropbox", "Keep", &[("access_token", "sl.y")]),
        ],
        photos_dir.clone(),
        dedup.clone(),
    );

    // Deleting a source only stages the change; local photos stay until Apply.
    let delete = s.post_empty_form("/api/sources/Dropbox");
    assert_eq!(delete.status(), 303);
    assert!(
        paths[1].exists(),
        "staged deletion must not remove photos yet"
    );
    let finish_page = s.get("/finish").text().expect("read finish page");
    assert!(
        finish_page.contains("deletes its locally stored photos"),
        "finish page must warn about photo deletion: {finish_page}"
    );

    // Reverting leaves the source and its photos intact.
    let revert = s.post_empty_form("/api/revert");
    assert_eq!(revert.status(), 303);
    assert!(paths[1].exists());
    assert_eq!(
        index::count_photos_by_source(&photos_dir, "Dropbox").unwrap(),
        1
    );

    // Apply the deletion: only Dropbox photos and hashes disappear.
    let delete = s.post_empty_form("/api/sources/Dropbox");
    assert_eq!(delete.status(), 303);
    let response = s.post_empty_form("/api/finish");
    assert_eq!(response.status(), 200);
    assert!(s.server.finished());

    assert!(paths[0].exists(), "USB photo must be kept");
    assert!(!paths[1].exists(), "removed source photo must be deleted");
    assert!(paths[2].exists(), "remaining source photo must be kept");
    assert_eq!(
        index::count_photos_by_source(&photos_dir, index::USB_SOURCE).unwrap(),
        1
    );
    assert_eq!(
        index::count_photos_by_source(&photos_dir, "Dropbox").unwrap(),
        0
    );
    assert_eq!(
        index::count_photos_by_source(&photos_dir, "Keep").unwrap(),
        1
    );
    let dedup = dedup.lock().unwrap();
    assert!(!dedup.contains(&22), "removed photo hash must be dropped");
    assert!(dedup.contains(&11));
    assert!(dedup.contains(&33));
}

#[test]
fn removing_all_remote_sources_keeps_usb_photos_and_allows_finish() {
    let dir = tempfile::tempdir().unwrap();
    let photos_dir = dir.path().join("photos");
    let paths = write_photo_index(
        &photos_dir,
        &[
            ("drop.jpg", 42, "Dropbox"),
            ("usb.jpg", 43, index::USB_SOURCE),
        ],
    );
    let dedup = Arc::new(Mutex::new(HashSet::from([42, 43])));
    let s = TestServer::start_with_library(
        vec![staged_source(
            "dropbox",
            "Dropbox",
            &[("access_token", "sl.x")],
        )],
        photos_dir.clone(),
        dedup.clone(),
    );

    assert_eq!(s.post_empty_form("/api/sources/Dropbox").status(), 303);
    assert_eq!(s.post_empty_form("/api/finish").status(), 200);
    assert!(!paths[0].exists());
    assert!(paths[1].exists());
    assert!(!dedup.lock().unwrap().contains(&42));
    assert!(dedup.lock().unwrap().contains(&43));
}
