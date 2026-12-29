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

use crate::display::DisplayClient;
use crate::index::{self, IndexReader};
use notify::{Config as NotifyConfig, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fallback check for index changes when a filesystem notification is missed
/// or delayed. Watcher events still wake the loop immediately; this is only a
/// low-frequency safety net that avoids relying on notifications alone.
const INDEX_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Run the display loop: stream photos from the index and send them to the display app.
pub fn run_display_loop(
    index_dir: &Path,
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    let (mut index_path, mut metadata) = index::init_index(index_dir)?;
    log::info!("Display loop using index: {}", index_path.display());

    // Compact index on startup if ghost ratio > 50%
    if metadata.ghost_ratio() > 0.5 {
        log::info!(
            "Compacting index (ghost ratio: {:.2})",
            metadata.ghost_ratio()
        );
        metadata = index::compact_index(index_dir, &metadata)?;
        index_path = index_dir.join(index::build_index_filename(&metadata));
    }

    let mut reader = IndexReader::open(&index_path, metadata)?;

    // Pick a random starting line within the valid range
    let valid_count = metadata.valid_count;
    let start_line = if valid_count > 0 {
        let random_offset = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as usize
            % valid_count;
        metadata.start_line + random_offset
    } else {
        metadata.start_line
    };

    if valid_count > 0 {
        reader.seek_to(start_line)?;
        log::info!("Starting display from line {}", start_line);
    }

    let mut display = DisplayClient::new(socket_path);

    // Set up file watcher for index changes
    let (notify_tx, notify_rx) = std::sync::mpsc::channel();
    let mut watcher: RecommendedWatcher = Watcher::new(
        move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res {
                let _ = notify_tx.send(event);
            }
        },
        NotifyConfig::default().with_poll_interval(Duration::from_secs(1)),
    )
    .map_err(|e| io::Error::other(e.to_string()))?;

    watcher
        .watch(index_dir, RecursiveMode::NonRecursive)
        .map_err(|e| io::Error::other(e.to_string()))?;

    let mut current_line = reader.current_line();
    let mut last_index_check = Instant::now();
    let mut index_check_requested = false;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            log::info!("Display loop shutting down");
            display.close();
            break;
        }

        // Drain all pending watcher events. A burst of events (for example
        // several imports in a row) is handled in one pass instead of one
        // event per loop iteration.
        while notify_rx.try_recv().is_ok() {
            index_check_requested = true;
        }

        // Check the index on watcher events and on a short fallback interval.
        // The fallback means a missed or delayed filesystem notification can
        // never leave the slideshow stuck on an empty index.
        if index_check_requested || last_index_check.elapsed() >= INDEX_POLL_INTERVAL {
            index_check_requested = false;
            last_index_check = Instant::now();
            let (new_path, new_meta) = index::init_index(index_dir)?;
            if new_path != index_path || new_meta != metadata {
                log::info!("Index file changed, reopening");
                index_path = new_path;
                metadata = new_meta;
                reader = IndexReader::open(&index_path, metadata)?;
                if let Err(e) = reader.seek_to(current_line) {
                    log::warn!("Failed to seek to previous position: {}", e);
                    // If seek fails, just start from the beginning of valid lines
                    let _ = reader.seek_to(metadata.start_line);
                    current_line = metadata.start_line;
                }
            }
        }

        match reader.next_record() {
            Ok(Some(record)) => {
                current_line = record.line_number + 1;
                if let Err(e) = display.send_img(&record.path) {
                    log::warn!("Failed to send image to display: {}", e);
                    // Wait a bit before retrying
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Ok(None) => {
                // EOF reached, wrap to start_line
                if metadata.valid_count > 0 {
                    log::debug!("Reached end of index, wrapping to start");
                    if let Err(e) = reader.seek_to(metadata.start_line) {
                        log::warn!("Failed to wrap to start: {}", e);
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    current_line = metadata.start_line;
                } else {
                    // No valid photos. Block until an event arrives or the
                    // fallback poll is due, so a missed notification cannot
                    // leave the frame stuck on the status screen forever.
                    let remaining = INDEX_POLL_INTERVAL.saturating_sub(last_index_check.elapsed());
                    if remaining.is_zero() {
                        continue;
                    }
                    match notify_rx.recv_timeout(remaining) {
                        Ok(_) => index_check_requested = true,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            log::warn!("Index watcher disconnected; polling for changes");
                            std::thread::sleep(remaining);
                        }
                    }
                }
            }
            Err(e) => {
                log::warn!("Error reading index: {}", e);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }

    Ok(())
}
