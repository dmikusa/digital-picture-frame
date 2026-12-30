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

//! Privileged system operations used by the updater.
//!
//! Everything that shells out to `dpkg-deb`, `apt-get`/`dpkg`, or `systemctl`
//! goes through [`SystemBackend`] so the install, rollback, guard, GC, and
//! adopt logic can be tested on macOS with an in-memory fake.

use crate::update::package::{PackageMetadata, RELEASE_PACKAGE_PREFIX};
use crate::update::{Result, UpdateError};
use std::path::Path;
use std::process::{Command, Output};

/// Operations the updater needs from the operating system.
pub trait SystemBackend {
    /// Read control metadata from a verified `.deb`.
    fn inspect_package(&self, deb: &Path) -> Result<PackageMetadata>;
    /// Install a local `.deb` alongside any existing release packages.
    fn install_package(&self, deb: &Path) -> Result<()>;
    /// Purge an installed release package.
    fn purge_package(&self, package: &str) -> Result<()>;
    /// Names of all installed Debian packages.
    fn installed_packages(&self) -> Result<Vec<String>>;
    /// Ask systemd to reload unit files.
    fn daemon_reload(&self) -> Result<()>;
    /// Restart (or start) the given units.
    fn restart_units(&self, units: &[String]) -> Result<()>;
    /// Whether a unit is active according to systemd.
    fn is_active(&self, unit: &str) -> Result<bool>;

    /// Whether a single package is installed.
    fn package_installed(&self, package: &str) -> Result<bool> {
        Ok(self
            .installed_packages()?
            .iter()
            .any(|installed| installed == package))
    }
}

/// Production backend that shells out to the real system tools.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealBackend;

impl SystemBackend for RealBackend {
    fn inspect_package(&self, deb: &Path) -> Result<PackageMetadata> {
        let output = Command::new("dpkg-deb")
            .arg("-f")
            .arg(deb)
            .output()
            .map_err(|e| {
                UpdateError::Io(format!(
                    "failed to run dpkg-deb for {}: {}",
                    deb.display(),
                    e
                ))
            })?;
        if !output.status.success() {
            return Err(UpdateError::Verification(format!(
                "dpkg-deb could not read {}: {}",
                deb.display(),
                output_text(&output)
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        PackageMetadata::parse_control(&text)
    }

    fn install_package(&self, deb: &Path) -> Result<()> {
        let absolute = std::fs::canonicalize(deb).map_err(|e| {
            UpdateError::Io(format!(
                "failed to resolve package path {}: {}",
                deb.display(),
                e
            ))
        })?;
        let apt_path = absolute.to_string_lossy().into_owned();

        match run_with_frontend(
            "apt-get",
            &["install", "-y", "--no-install-recommends", &apt_path],
        ) {
            Ok(output) if output.status.success() => Ok(()),
            Ok(apt_output) => {
                let apt_error = output_text(&apt_output);
                run_dpkg_install(&absolute)
                    .map_err(|dpkg_error| {
                        UpdateError::Io(format!(
                            "failed to install package {}: apt-get failed ({}); dpkg fallback failed ({})",
                            absolute.display(),
                            apt_error,
                            dpkg_error
                        ))
                    })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => run_dpkg_install(&absolute)
                .map_err(|dpkg_error| {
                    UpdateError::Io(format!(
                        "failed to install package {}: apt-get is not available; dpkg failed ({})",
                        absolute.display(),
                        dpkg_error
                    ))
                }),
            Err(err) => Err(UpdateError::Io(format!(
                "failed to run apt-get install for {}: {}",
                absolute.display(),
                err
            ))),
        }
    }

    fn purge_package(&self, package: &str) -> Result<()> {
        match run_with_frontend("apt-get", &["purge", "-y", package]) {
            Ok(output) if output.status.success() => Ok(()),
            Ok(apt_output) => {
                let apt_error = output_text(&apt_output);
                run_with_frontend("dpkg", &["--purge", package])
                    .map_err(|dpkg_error| {
                        UpdateError::Io(format!(
                            "failed to purge package {}: apt-get failed ({}); dpkg fallback failed ({})",
                            package, apt_error, dpkg_error
                        ))
                    })
                    .and_then(|output| {
                        if output.status.success() {
                            Ok(())
                        } else {
                            Err(UpdateError::Io(format!(
                                "failed to purge package {}: apt-get failed ({}); dpkg failed ({})",
                                package,
                                apt_error,
                                output_text(&output)
                            )))
                        }
                    })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                run_with_frontend("dpkg", &["--purge", package])
                    .map_err(|e| {
                        UpdateError::Io(format!("failed to run dpkg --purge {}: {}", package, e))
                    })
                    .and_then(|output| {
                        if output.status.success() {
                            Ok(())
                        } else {
                            Err(UpdateError::Io(format!(
                                "failed to purge package {}: dpkg failed ({})",
                                package,
                                output_text(&output)
                            )))
                        }
                    })
            }
            Err(err) => Err(UpdateError::Io(format!(
                "failed to run apt-get purge {}: {}",
                package, err
            ))),
        }
    }

    fn installed_packages(&self) -> Result<Vec<String>> {
        let output = Command::new("dpkg-query")
            .args(["-W", "-f=${Package}\\n"])
            .output()
            .map_err(|e| UpdateError::Io(format!("failed to run dpkg-query: {}", e)))?;
        if !output.status.success() {
            return Err(UpdateError::Io(format!(
                "dpkg-query failed: {}",
                output_text(&output)
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    fn daemon_reload(&self) -> Result<()> {
        let output = Command::new("systemctl")
            .arg("daemon-reload")
            .output()
            .map_err(|e| {
                UpdateError::Health(format!("failed to run systemctl daemon-reload: {}", e))
            })?;
        if output.status.success() {
            Ok(())
        } else {
            Err(UpdateError::Health(format!(
                "systemctl daemon-reload failed ({})",
                output_text(&output)
            )))
        }
    }

    fn restart_units(&self, units: &[String]) -> Result<()> {
        if units.is_empty() {
            return Ok(());
        }
        let output = Command::new("systemctl")
            .arg("restart")
            .args(units)
            .output()
            .map_err(|e| UpdateError::Health(format!("failed to run systemctl restart: {}", e)))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(UpdateError::Health(format!(
                "systemctl restart {} failed ({})",
                units.join(" "),
                output_text(&output)
            )))
        }
    }

    fn is_active(&self, unit: &str) -> Result<bool> {
        let output = Command::new("systemctl")
            .args(["is-active", "--quiet", unit])
            .output()
            .map_err(|e| {
                UpdateError::Health(format!("failed to run systemctl for {}: {}", unit, e))
            })?;
        Ok(output.status.success())
    }
}

fn run_with_frontend(program: &str, args: &[&str]) -> std::io::Result<Output> {
    Command::new(program)
        .args(args)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .output()
}

fn run_dpkg_install(absolute: &Path) -> std::result::Result<(), String> {
    let path = absolute.to_string_lossy();
    let output = run_with_frontend("dpkg", &["-i", &path]).map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(output_text(&output))
    }
}

fn output_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        stderr.trim().to_string()
    };
    if text.is_empty() {
        format!("exit status {}", output.status)
    } else {
        text
    }
}

/// Canonical Debian architecture for the current host.
pub(crate) fn host_arch() -> String {
    match std::env::consts::ARCH {
        "aarch64" => "arm64".to_string(),
        "x86_64" => "amd64".to_string(),
        other => other.to_string(),
    }
}

/// Name of a release package, for filtering `installed_packages`.
pub(crate) fn is_release_package(package: &str) -> bool {
    package.starts_with(RELEASE_PACKAGE_PREFIX)
}

#[cfg(test)]
pub(crate) use fake::{FakeBackend, FakeCall};

#[cfg(test)]
mod fake {
    use super::*;
    use crate::update::package::release_package_name;
    use crate::update::systemd::RELEASE_SYSTEMD_SUBDIR;
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const BINARIES: [&str; 3] = [
        "photo-frame-manager",
        "photo-frame-display",
        "photo-frame-update",
    ];
    const UNITS: [&str; 4] = [
        "photo-frame-display.service",
        "photo-frame-manager.service",
        "photo-frame-hdmi-shutdown.service",
        "photo-frame-update-guard.service",
    ];

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum FakeCall {
        Install(PathBuf),
        Purge(String),
        DaemonReload,
        Restart(Vec<String>),
    }

    #[derive(Default)]
    struct FakeState {
        installed: HashSet<String>,
        calls: Vec<FakeCall>,
        fail_install: bool,
        fail_purge: bool,
        fail_daemon_reload: bool,
        fail_restart: bool,
        skip_release_layout: bool,
        active: HashSet<String>,
    }

    pub(crate) struct FakeBackend {
        root: PathBuf,
        state: RefCell<FakeState>,
    }

    impl FakeBackend {
        pub(crate) fn new(root: PathBuf) -> Self {
            Self {
                root,
                state: RefCell::new(FakeState::default()),
            }
        }

        pub(crate) fn calls(&self) -> Vec<FakeCall> {
            self.state.borrow().calls.clone()
        }

        pub(crate) fn clear_calls(&self) {
            self.state.borrow_mut().calls.clear();
        }

        pub(crate) fn installed(&self) -> Vec<String> {
            let mut packages: Vec<String> = self.state.borrow().installed.iter().cloned().collect();
            packages.sort();
            packages
        }

        pub(crate) fn add_installed_package(&self, package: &str) {
            self.state
                .borrow_mut()
                .installed
                .insert(package.to_string());
        }

        pub(crate) fn set_fail_install(&self, fail: bool) {
            self.state.borrow_mut().fail_install = fail;
        }

        pub(crate) fn set_fail_purge(&self, fail: bool) {
            self.state.borrow_mut().fail_purge = fail;
        }

        pub(crate) fn set_fail_daemon_reload(&self, fail: bool) {
            self.state.borrow_mut().fail_daemon_reload = fail;
        }

        pub(crate) fn set_fail_restart(&self, fail: bool) {
            self.state.borrow_mut().fail_restart = fail;
        }

        pub(crate) fn set_skip_release_layout(&self, skip: bool) {
            self.state.borrow_mut().skip_release_layout = skip;
        }

        pub(crate) fn set_active(&self, unit: &str, active: bool) {
            let mut state = self.state.borrow_mut();
            if active {
                state.active.insert(unit.to_string());
            } else {
                state.active.remove(unit);
            }
        }

        pub(crate) fn seed_release(&self, version: &str) {
            self.create_release_layout(version);
            self.add_installed_package(&release_package_name(version));
        }

        pub(crate) fn create_release_layout(&self, version: &str) {
            let release = self.root.join("releases").join(version);
            let bin = release.join("bin");
            let systemd = release.join(RELEASE_SYSTEMD_SUBDIR);
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&systemd).unwrap();
            for name in BINARIES {
                let path = bin.join(name);
                fs::write(&path, format!("#!/bin/sh\n# {} {}\n", name, version)).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for unit in UNITS {
                let path = systemd.join(unit);
                fs::write(&path, format!("[Unit]\nDescription={} {}\n", unit, version)).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }

    impl SystemBackend for FakeBackend {
        fn inspect_package(&self, deb: &Path) -> Result<PackageMetadata> {
            let bytes = fs::read(deb)
                .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", deb.display(), e)))?;
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                UpdateError::Verification(format!(
                    "fake package {} is not valid UTF-8 control data",
                    deb.display()
                ))
            })?;
            PackageMetadata::parse_control(text)
        }

        fn install_package(&self, deb: &Path) -> Result<()> {
            {
                let mut state = self.state.borrow_mut();
                state.calls.push(FakeCall::Install(deb.to_path_buf()));
                if state.fail_install {
                    return Err(UpdateError::Io("fake package install failed".to_string()));
                }
            }
            let metadata = self.inspect_package(deb)?;
            if !self.state.borrow().skip_release_layout {
                self.create_release_layout(&metadata.version);
            }
            self.state.borrow_mut().installed.insert(metadata.package);
            Ok(())
        }

        fn purge_package(&self, package: &str) -> Result<()> {
            let mut state = self.state.borrow_mut();
            state.calls.push(FakeCall::Purge(package.to_string()));
            if state.fail_purge {
                return Err(UpdateError::Io(format!(
                    "fake purge failed for {}",
                    package
                )));
            }
            state.installed.remove(package);
            Ok(())
        }

        fn installed_packages(&self) -> Result<Vec<String>> {
            Ok(self.state.borrow().installed.iter().cloned().collect())
        }

        fn daemon_reload(&self) -> Result<()> {
            let mut state = self.state.borrow_mut();
            state.calls.push(FakeCall::DaemonReload);
            if state.fail_daemon_reload {
                return Err(UpdateError::Health("fake daemon-reload failed".to_string()));
            }
            Ok(())
        }

        fn restart_units(&self, units: &[String]) -> Result<()> {
            let mut state = self.state.borrow_mut();
            state.calls.push(FakeCall::Restart(units.to_vec()));
            if state.fail_restart {
                return Err(UpdateError::Health("fake restart failed".to_string()));
            }
            Ok(())
        }

        fn is_active(&self, unit: &str) -> Result<bool> {
            Ok(self.state.borrow().active.contains(unit))
        }
    }
}
