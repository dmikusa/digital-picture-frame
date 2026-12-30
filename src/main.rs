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

use photo_frame_manager::config::Config;
use photo_frame_manager::import;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Acquire an exclusive PID lock at /tmp/photo-frame.lock.
/// Returns the lock file (must be kept alive for the lock to hold).
fn acquire_pid_lock() -> Result<std::fs::File, String> {
    let lock_path = std::path::Path::new(photo_frame_manager::config_mode::MANAGER_PID_LOCK_PATH);

    // Check for stale lock file from a previous (crashed) instance.
    if lock_path.exists() {
        if let Ok(contents) = std::fs::read_to_string(lock_path) {
            if let Ok(pid) = contents.trim().parse::<u32>() {
                let our_pid = std::process::id();
                if pid != our_pid {
                    let running = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
                    if running {
                        return Err(format!(
                            "Another instance of photo-frame-manager is already running (PID {})",
                            pid
                        ));
                    } else {
                        eprintln!("Removing stale lock file from PID {}", pid);
                        let _ = std::fs::remove_file(lock_path);
                    }
                }
            }
        }
    }

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(lock_path)
        .map_err(|e| format!("Failed to open lock file: {}", e))?;

    let pid = std::process::id();
    writeln!(file, "{}", pid).map_err(|e| format!("Failed to write PID: {}", e))?;

    let fd = file.as_raw_fd();
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "Another instance of photo-frame-manager is already running (lock file in use): {}",
            err
        ));
    }

    Ok(file)
}

fn print_help(name: &str) {
    println!("Digital photo frame manager for Raspberry Pi");
    println!();
    println!("Usage: {} [OPTIONS] <config.toml>", name);
    println!();
    println!("Arguments:");
    println!("  <config.toml>    Path to the TOML configuration file");
    println!();
    println!("Options:");
    println!("  --import-dir <dir>   Import photos from a local directory and exit");
    println!("  -h, --help           Print this help message and exit");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Standalone root service for the optional HDMI-disconnect shutdown trigger.
    if args.get(1).map(String::as_str) == Some("--watch-hdmi-shutdown") {
        let Some(config_path) = args.get(2) else {
            eprintln!("Error: --watch-hdmi-shutdown requires <config.toml>");
            std::process::exit(1);
        };
        if let Err(e) =
            photo_frame_manager::shutdown::run_hdmi_shutdown_service(Path::new(config_path))
        {
            eprintln!("HDMI shutdown watcher error: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Parse optional flags
    let mut import_dir: Option<PathBuf> = None;
    let mut config_path_arg: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        if args[i] == "-h" || args[i] == "--help" {
            print_help(&args[0]);
            std::process::exit(0);
        } else if args[i] == "--import-dir" {
            if i + 1 >= args.len() {
                eprintln!("Error: --import-dir requires an argument");
                eprintln!("Usage: {} [OPTIONS] <config.toml>", args[0]);
                std::process::exit(1);
            }
            import_dir = Some(PathBuf::from(&args[i + 1]));
            i += 2;
        } else if args[i].starts_with("-") {
            eprintln!("Error: unknown option {}", args[i]);
            eprintln!("Usage: {} [OPTIONS] <config.toml>", args[0]);
            std::process::exit(1);
        } else {
            config_path_arg = Some(args[i].clone());
            i += 1;
        }
    }

    let config_path = match config_path_arg {
        Some(p) => PathBuf::from(p),
        None => {
            print_help(&args[0]);
            std::process::exit(1);
        }
    };

    // Set up signal handling before taking the PID lock so the CLI can never
    // send SIGUSR1 during startup before the default action is overridden.
    let mut signals = match signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGUSR1,
    ]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to set up signal handler: {}", e);
            std::process::exit(1);
        }
    };

    // Acquire PID lock before doing anything else
    let _lock_file = match acquire_pid_lock() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };
    let config = match Config::from_file(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to load config: {}", e);
            std::process::exit(1);
        }
    };

    // Initialize logger
    if let Err(e) = photo_frame_manager::logger::TmpfsLogger::init(
        PathBuf::from("/tmp/photo-frame.log"),
        config.log_max_size,
        config.log_max_files,
    ) {
        eprintln!("Failed to initialize logger: {}", e);
        std::process::exit(1);
    }

    log::info!(
        "Starting photo-frame-manager version {}",
        photo_frame_manager::version::current_release_version()
    );
    log::info!("{}", config);

    // Ensure photos directory exists
    if let Err(e) = std::fs::create_dir_all(&config.photos_dir) {
        log::error!("Failed to create photos directory: {}", e);
        std::process::exit(1);
    }

    // Initialize or find index
    let (index_path, metadata) = match photo_frame_manager::index::init_index(&config.photos_dir) {
        Ok(result) => result,
        Err(e) => {
            log::error!("Failed to initialize index: {}", e);
            std::process::exit(1);
        }
    };
    log::info!(
        "Index: {} (start_line={}, valid_count={})",
        index_path.display(),
        metadata.start_line,
        metadata.valid_count
    );

    // Compact index if ghost ratio > 50%
    let metadata = if metadata.ghost_ratio() > 0.5 {
        log::info!(
            "Compacting index (ghost ratio: {:.2})",
            metadata.ghost_ratio()
        );
        match photo_frame_manager::index::compact_index(&config.photos_dir, &metadata) {
            Ok(new_meta) => new_meta,
            Err(e) => {
                log::error!("Failed to compact index: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        metadata
    };

    // Build deduplication set
    let dedup_set = match photo_frame_manager::index::build_dedup_set(&index_path, &metadata) {
        Ok(set) => {
            log::info!("Loaded {} unique photo hashes", set.len());
            Arc::new(Mutex::new(set))
        }
        Err(e) => {
            log::error!("Failed to build dedup set: {}", e);
            std::process::exit(1);
        }
    };

    // Optional one-time import from a local directory
    if let Some(dir) = import_dir {
        let abs_dir = match dir.canonicalize() {
            Ok(d) => d,
            Err(e) => {
                log::error!(
                    "Failed to resolve import directory {}: {}",
                    dir.display(),
                    e
                );
                std::process::exit(1);
            }
        };
        if abs_dir.exists() && abs_dir.is_dir() {
            log::info!("Importing photos from: {}", abs_dir.display());
            if let Err(e) = photo_frame_manager::import::import_from_directory(
                &abs_dir,
                &config.photos_dir,
                &config.photos_dir,
                &dedup_set,
                &config,
            ) {
                log::error!("Directory import failed: {}", e);
            }
        } else {
            log::error!(
                "Import directory does not exist or is not a directory: {}",
                abs_dir.display()
            );
            std::process::exit(1);
        }
    }

    // Shared shutdown flag and config-mode toggle request flag.
    let shutdown = Arc::new(AtomicBool::new(false));
    let config_toggle = Arc::new(AtomicBool::new(false));

    // Spawn display thread
    let display_shutdown = shutdown.clone();
    let display_socket = config.display_socket_path.clone();
    let display_photos_dir = config.photos_dir.clone();
    let _display_handle = std::thread::spawn(move || {
        if let Err(e) = photo_frame_manager::app::run_display_loop(
            &display_photos_dir,
            &display_socket,
            display_shutdown,
        ) {
            log::error!("Display loop error: {}", e);
        }
    });

    // Shared channel for USB mount events (config mode + USB watcher)
    let (event_tx, event_rx) = mpsc::channel::<import::MountEvent>();

    // Manual sync requests from the admin UI to the remote sync scheduler.
    let sync_trigger = Arc::new(import::remote::SyncTrigger::new());

    // Spawn USB watcher thread
    let usb_photos_dir = config.photos_dir.clone();
    let usb_index_dir = config.photos_dir.clone();
    let usb_dedup_set = dedup_set.clone();
    let usb_config = config.clone();
    let usb_shutdown = shutdown.clone();
    let _usb_handle = std::thread::spawn(move || {
        if let Err(e) = photo_frame_manager::import::watch_usb_mounts(
            usb_photos_dir,
            usb_index_dir,
            usb_dedup_set,
            usb_config,
            usb_shutdown,
            Some(event_tx),
        ) {
            log::error!("USB watcher error: {}", e);
        }
    });

    // Spawn config mode thread
    let mode_config = config.clone();
    let mode_config_path = config_path.clone();
    let mode_shutdown = shutdown.clone();
    let mode_runtime = photo_frame_manager::config_mode::ConfigModeRuntime {
        dedup_set: dedup_set.clone(),
        sync_trigger: sync_trigger.clone(),
        toggle_requested: config_toggle.clone(),
    };
    let control_socket = config.control_socket_path.clone();
    let _mode_handle = std::thread::spawn(move || {
        if let Err(e) = photo_frame_manager::config_mode::run_config_mode_loop(
            mode_config,
            mode_config_path,
            control_socket,
            mode_shutdown,
            event_rx,
            mode_runtime,
        ) {
            log::error!("Config mode error: {}", e);
        }
    });

    // Spawn remote sync scheduler thread. It watches the config file so
    // sources saved by config mode are picked up without a restart.
    let sync_config = config.clone();
    let sync_config_path = config_path.clone();
    let sync_dedup = dedup_set.clone();
    let sync_shutdown = shutdown.clone();
    let sync_scheduler_trigger = sync_trigger;
    let _sync_handle = std::thread::spawn(move || {
        if let Err(e) = photo_frame_manager::import::remote::run_sync_scheduler(
            sync_config,
            sync_config_path,
            sync_dedup,
            sync_shutdown,
            sync_scheduler_trigger,
        ) {
            log::error!("Remote sync scheduler error: {}", e);
        }
    });

    // Wait for signal
    for sig in signals.forever() {
        match sig {
            signal_hook::consts::SIGUSR1 => {
                log::info!("Received SIGUSR1: requesting config mode toggle");
                config_toggle.store(true, Ordering::Relaxed);
            }
            signal_hook::consts::SIGTERM | signal_hook::consts::SIGINT => {
                log::info!("Received signal {}, shutting down", sig);
                shutdown.store(true, Ordering::Relaxed);
                break;
            }
            _ => {}
        }
    }

    // Give threads a brief moment to see the flag and clean up.
    // We do NOT join() because worker threads may be blocked in I/O
    // (socket reads, inotify waits) and could hang indefinitely.
    // The OS cleans up Unix sockets and file descriptors on process exit.
    std::thread::sleep(Duration::from_millis(200));

    // The config-mode thread polls every 500 ms, so it may not have seen the
    // flag yet. Remove the setup fallback here as well: it contains a password
    // and must not outlive the process that owns it.
    if let Err(e) = photo_frame_manager::config_mode::remove_setup_credentials(
        std::path::Path::new(photo_frame_manager::config_mode::SETUP_CREDENTIALS_PATH),
    ) {
        log::warn!("Could not remove setup credentials on shutdown: {}", e);
    }

    log::info!("Shutdown complete");
}
