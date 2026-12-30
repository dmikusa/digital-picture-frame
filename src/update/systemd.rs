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

//! Stable systemd unit symlinks for versioned releases.
//!
//! Release packages install their unit files under
//! `/opt/photo-frame/releases/<version>/systemd/`. Stable symlinks in
//! `/etc/systemd/system/photo-frame-*.service` point through the `current`
//! symlink, so flipping `current` switches both binaries and unit files
//! together. Enablement links live in `multi-user.target.wants/`.

use crate::update::{Result, UpdateError};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Directory under the release root holding unit files.
pub const RELEASE_SYSTEMD_SUBDIR: &str = "systemd";
/// Enablement directory under the systemd unit directory.
pub const WANTS_DIR: &str = "multi-user.target.wants";

/// True for unit names this updater manages.
fn is_managed_unit(name: &str) -> bool {
    name.starts_with("photo-frame-") && name.ends_with(".service")
}

/// Units shipped by a release, sorted by name.
pub fn release_units(paths: &crate::update::Paths, version: &str) -> Result<Vec<String>> {
    let dir = paths.release_dir(version).join(RELEASE_SYSTEMD_SUBDIR);
    let entries = fs::read_dir(&dir).map_err(|e| {
        UpdateError::State(format!(
            "release {} has no usable systemd unit directory {}: {}",
            version,
            dir.display(),
            e
        ))
    })?;
    let mut units = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", dir.display(), e)))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_managed_unit(&name) {
            continue;
        }
        let file_type = entry.file_type().map_err(|e| {
            UpdateError::Io(format!(
                "failed to inspect {}: {}",
                entry.path().display(),
                e
            ))
        })?;
        if file_type.is_file() {
            units.push(name);
        }
    }
    units.sort();
    Ok(units)
}

/// Reconcile stable unit links and enablement links for `version`.
///
/// Passing `None` removes all managed links. Stale managed links whose unit is
/// no longer present in the target release are removed too.
pub fn reconcile_units(paths: &crate::update::Paths, version: Option<&str>) -> Result<()> {
    let units = match version {
        Some(version) => release_units(paths, version)?,
        None => Vec::new(),
    };
    let systemd_dir = absolute_path(&paths.systemd_dir())?;
    let wants_dir = systemd_dir.join(WANTS_DIR);

    if !units.is_empty() {
        fs::create_dir_all(&systemd_dir).map_err(|e| {
            UpdateError::Io(format!("failed to create {}: {}", systemd_dir.display(), e))
        })?;
        fs::create_dir_all(&wants_dir).map_err(|e| {
            UpdateError::Io(format!("failed to create {}: {}", wants_dir.display(), e))
        })?;
    }

    remove_stale_links(&systemd_dir, &units)?;
    remove_stale_links(&wants_dir, &units)?;

    if units.is_empty() {
        return Ok(());
    }

    let current_link = absolute_path(&paths.current_link())?;
    for unit in &units {
        let target = current_link.join(RELEASE_SYSTEMD_SUBDIR).join(unit);
        replace_symlink(&systemd_dir.join(unit), &target)?;
        // Enablement links point at the stable unit symlink, not directly at a
        // release, so systemd keeps following `current`.
        let enable_target = systemd_dir.join(unit);
        replace_symlink(&wants_dir.join(unit), &enable_target)?;
    }
    Ok(())
}

fn remove_stale_links(dir: &Path, desired: &[String]) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(UpdateError::Io(format!(
                "failed to read {}: {}",
                dir.display(),
                err
            )))
        }
    };
    for entry in entries {
        let entry = entry
            .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", dir.display(), e)))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_managed_unit(&name) || desired.contains(&name) {
            continue;
        }
        let file_type = entry.file_type().map_err(|e| {
            UpdateError::Io(format!(
                "failed to inspect {}: {}",
                entry.path().display(),
                e
            ))
        })?;
        if file_type.is_symlink() {
            fs::remove_file(entry.path()).map_err(|e| {
                UpdateError::Io(format!(
                    "failed to remove stale unit link {}: {}",
                    entry.path().display(),
                    e
                ))
            })?;
        }
    }
    Ok(())
}

fn replace_symlink(link: &Path, target: &Path) -> Result<()> {
    if let Ok(existing) = fs::read_link(link) {
        if existing == target {
            return Ok(());
        }
    }
    if let Ok(metadata) = fs::symlink_metadata(link) {
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            return Err(UpdateError::State(format!(
                "cannot replace directory {} with a unit symlink",
                link.display()
            )));
        }
    }

    let parent = link
        .parent()
        .ok_or_else(|| UpdateError::Io(format!("{} has no parent directory", link.display())))?;
    let temp = parent.join(format!(
        ".photo-frame-link-{}-{}",
        std::process::id(),
        unique_nonce()
    ));
    let _ = fs::remove_file(&temp);
    symlink(target, &temp).map_err(|e| {
        UpdateError::Io(format!(
            "failed to create temporary symlink {}: {}",
            temp.display(),
            e
        ))
    })?;
    if let Err(err) = fs::rename(&temp, link) {
        let _ = fs::remove_file(&temp);
        return Err(UpdateError::Io(format!(
            "failed to install unit symlink {}: {}",
            link.display(),
            err
        )));
    }
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| UpdateError::Io(format!("failed to read current directory: {}", e)))?;
        Ok(cwd.join(path))
    }
}

fn unique_nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Paths;

    const UNITS: [&str; 4] = [
        "photo-frame-display.service",
        "photo-frame-manager.service",
        "photo-frame-hdmi-shutdown.service",
        "photo-frame-update-guard.service",
    ];

    fn env() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt");
        let state = dir.path().join("state");
        let systemd = dir.path().join("systemd");
        let paths = Paths::new(root, state)
            .with_log_path(dir.path().join("update.log"))
            .with_systemd_dir(systemd);
        (dir, paths)
    }

    fn seed_release(paths: &Paths, version: &str, units: &[&str]) {
        let systemd = paths.release_dir(version).join(RELEASE_SYSTEMD_SUBDIR);
        fs::create_dir_all(&systemd).unwrap();
        for unit in units {
            fs::write(
                systemd.join(unit),
                format!("[Unit]\nDescription={unit} {version}\n"),
            )
            .unwrap();
        }
    }

    #[test]
    fn test_reconcile_creates_stable_and_wants_links() {
        let (_dir, paths) = env();
        seed_release(&paths, "0.2.0", &UNITS);

        reconcile_units(&paths, Some("0.2.0")).unwrap();

        let systemd_dir = paths.systemd_dir();
        let current = paths.current_link();
        for unit in UNITS {
            let stable = systemd_dir.join(unit);
            assert_eq!(
                fs::read_link(&stable).unwrap(),
                current.join("systemd").join(unit)
            );
            let wants = systemd_dir.join(WANTS_DIR).join(unit);
            assert_eq!(fs::read_link(&wants).unwrap(), stable);
        }
    }

    #[test]
    fn test_reconcile_removes_stale_managed_links_only() {
        let (_dir, paths) = env();
        seed_release(&paths, "0.1.0", &UNITS);
        reconcile_units(&paths, Some("0.1.0")).unwrap();

        // A non-managed link must survive reconciliation.
        fs::create_dir_all(paths.systemd_dir()).unwrap();
        let other = paths.systemd_dir().join("other.service");
        symlink("/tmp/other.service", &other).unwrap();

        let reduced = ["photo-frame-display.service", "photo-frame-manager.service"];
        seed_release(&paths, "0.2.0", &reduced);
        reconcile_units(&paths, Some("0.2.0")).unwrap();

        assert!(other.symlink_metadata().is_ok());
        for removed in [
            "photo-frame-hdmi-shutdown.service",
            "photo-frame-update-guard.service",
        ] {
            assert!(!paths.systemd_dir().join(removed).symlink_metadata().is_ok());
            assert!(!paths
                .systemd_dir()
                .join(WANTS_DIR)
                .join(removed)
                .symlink_metadata()
                .is_ok());
        }
        for kept in reduced {
            assert!(paths.systemd_dir().join(kept).symlink_metadata().is_ok());
            assert!(paths
                .systemd_dir()
                .join(WANTS_DIR)
                .join(kept)
                .symlink_metadata()
                .is_ok());
        }
    }

    #[test]
    fn test_reconcile_updates_wrong_link_target() {
        let (_dir, paths) = env();
        seed_release(&paths, "0.1.0", &["photo-frame-display.service"]);
        fs::create_dir_all(paths.systemd_dir()).unwrap();
        let stable = paths.systemd_dir().join("photo-frame-display.service");
        symlink("/tmp/wrong.service", &stable).unwrap();

        reconcile_units(&paths, Some("0.1.0")).unwrap();

        assert_eq!(
            fs::read_link(&stable).unwrap(),
            paths
                .current_link()
                .join("systemd")
                .join("photo-frame-display.service")
        );
    }

    #[test]
    fn test_reconcile_none_clears_managed_links() {
        let (_dir, paths) = env();
        seed_release(&paths, "0.1.0", &UNITS);
        reconcile_units(&paths, Some("0.1.0")).unwrap();

        reconcile_units(&paths, None).unwrap();

        for unit in UNITS {
            assert!(!paths.systemd_dir().join(unit).symlink_metadata().is_ok());
            assert!(!paths
                .systemd_dir()
                .join(WANTS_DIR)
                .join(unit)
                .symlink_metadata()
                .is_ok());
        }
    }

    #[test]
    fn test_reconcile_missing_release_systemd_dir_errors() {
        let (_dir, paths) = env();
        assert!(matches!(
            reconcile_units(&paths, Some("0.2.0")).unwrap_err(),
            UpdateError::State(_)
        ));
    }

    #[test]
    fn test_release_units_lists_managed_files_sorted() {
        let (_dir, paths) = env();
        let dir = paths.release_dir("0.2.0").join(RELEASE_SYSTEMD_SUBDIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("photo-frame-manager.service"), b"").unwrap();
        fs::write(dir.join("photo-frame-display.service"), b"").unwrap();
        fs::write(dir.join("README"), b"").unwrap();
        assert_eq!(
            release_units(&paths, "0.2.0").unwrap(),
            vec![
                "photo-frame-display.service".to_string(),
                "photo-frame-manager.service".to_string()
            ]
        );
    }
}
