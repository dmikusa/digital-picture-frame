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

//! Local development harness for the config-mode admin UI.
//!
//! Runs only the admin HTTP server on loopback, with a throwaway config under
//! `target/dev-admin/`. No display app, USB watcher, or sync scheduler is
//! started, so all screens can be exercised on any development machine.
//!
//! Run with `make dev-ui` or `cargo run --example dev_admin`.

use photo_frame_manager::admin_server::{AdminServer, AUTH_USERNAME};
use photo_frame_manager::config::{AspectRatioMode, Config};
use photo_frame_manager::qr::generate_password;
use std::error::Error;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

fn main() -> Result<(), Box<dyn Error>> {
    let dev_dir = std::env::current_dir()?.join("target").join("dev-admin");
    let photos_dir = dev_dir.join("photos");
    std::fs::create_dir_all(&photos_dir)?;
    let config_path = dev_dir.join("config.toml");

    // Start each dev run from a clean configuration so every setup screen can
    // be reached from the beginning.
    let base = Config {
        photos_dir: photos_dir.clone(),
        display_socket_path: dev_dir.join("display.sock"),
        control_socket_path: dev_dir.join("control.sock"),
        native_resolution: "800x600".to_string(),
        aspect_ratio_mode: AspectRatioMode::Fit,
        batch_delete_size: 20,
        log_max_size: 262_144,
        log_max_files: 2,
        shutdown_on_hdmi_disconnect_seconds: 0,
        remote_sources: Vec::new(),
    };
    photo_frame_manager::config::save_config_atomic(&config_path, &base)?;

    let (index_path, metadata) = photo_frame_manager::index::init_index(&photos_dir)?;
    let dedup_set = Arc::new(Mutex::new(photo_frame_manager::index::build_dedup_set(
        &index_path,
        &metadata,
    )?));

    let password = generate_password();
    let server = AdminServer::new(password.clone(), base.remote_sources.clone())?
        .with_bind_addr("127.0.0.1")
        .with_status_path(photos_dir.join("sync-status.json"))
        .with_photos_dir(photos_dir.clone())
        .with_dedup_set(dedup_set)
        .with_config_save(&config_path, base);
    let port = server.port();

    println!("Photo Frame admin UI (local dev)");
    println!("  URL:      http://127.0.0.1:{port}/");
    println!("  Username: {AUTH_USERNAME}");
    println!("  Password: {password}");
    println!("  Config:   {}", config_path.display());
    println!("  Press Ctrl+C to stop. Applying changes saves the config and stops the server.");

    server.run(Arc::new(AtomicBool::new(false)))?;

    println!("Setup finished; saved config to {}", config_path.display());
    Ok(())
}
