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

//! Runtime release identification for startup logs.
//!
//! Installed binaries run from `/opt/photo-frame/releases/<version>/bin/...`,
//! reached through the `current` symlink. Reading the resolved executable path
//! gives the exact installed release (including its commit suffix) without
//! baking a version into each binary at build time.

use std::path::Path;

/// Extract the release directory name from an executable path shaped like
/// `<root>/releases/<version>/bin/<binary>`.
pub fn release_version_from_exe_path(path: &Path) -> Option<&str> {
    let components: Vec<_> = path.components().collect();
    let len = components.len();
    if len < 4 {
        return None;
    }
    let releases = components[len - 4].as_os_str();
    let version = components[len - 3].as_os_str();
    let bin = components[len - 2].as_os_str();
    if releases == "releases" && bin == "bin" {
        version.to_str().filter(|value| !value.is_empty())
    } else {
        None
    }
}

/// Release name for the running binary, falling back to the Cargo package
/// version for local development builds.
pub fn current_release_version() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(version) = release_version_from_exe_path(&exe) {
            return version.to_string();
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_release_version_from_exe_path() {
        assert_eq!(
            release_version_from_exe_path(Path::new(
                "/opt/photo-frame/releases/0.4.0-abc1234/bin/photo-frame-manager"
            )),
            Some("0.4.0-abc1234")
        );
        assert_eq!(
            release_version_from_exe_path(Path::new(
                "/opt/photo-frame/releases/0.4.0-abc1234/bin/photo-frame-update"
            )),
            Some("0.4.0-abc1234")
        );
    }

    #[test]
    fn test_release_version_from_exe_path_rejects_other_paths() {
        assert_eq!(
            release_version_from_exe_path(Path::new("/usr/local/bin/photo-frame-manager")),
            None
        );
        assert_eq!(
            release_version_from_exe_path(Path::new(
                "/opt/photo-frame/releases/0.4.0/bin/other/binary"
            )),
            None
        );
    }
}
