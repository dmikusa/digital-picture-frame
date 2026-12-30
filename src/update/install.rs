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

//! Install, rollback, GC, adopt, and boot-guard operations.
//!
//! Every operation follows the same rule: verify first, then install the new
//! unique release package, then flip the `current` symlink with a single
//! `rename()`. Systemd unit symlinks point through `current`, so the flip
//! switches binaries and units together. If a health check fails the symlink
//! goes back to the previous release and the failed package is purged.

use crate::update::audit::{append_audit, AuditRecord};
use crate::update::backend::{host_arch, is_release_package};
use crate::update::checksum::{
    normalize_sha256, parse_sidecar, read_small, sha256_file, verify_sha256,
};
use crate::update::health::{restart_services, HealthCheck, Services};
use crate::update::package::release_package_name;
use crate::update::signature::{verify_signature, MAX_SIGNATURE_BYTES};
use crate::update::state::{sync_dir, Pending, State};
use crate::update::systemd::reconcile_units;
use crate::update::{
    compare_versions, is_safe_version, Paths, Result, SystemBackend, TrustedKey, UpdateError,
};
use chrono::{SecondsFormat, Utc};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::Url;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_SIDECAR_BYTES: u64 = 8 * 1024;
const MAX_PACKAGE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const GC_RECENT_KEEP: usize = 4;

/// Binaries every release directory must contain.
pub(crate) const REQUIRED_BINARIES: [&str; 3] = [
    "photo-frame-manager",
    "photo-frame-display",
    "photo-frame-update",
];

/// Systemd units every release directory must contain.
pub(crate) const REQUIRED_UNITS: [&str; 4] = [
    "photo-frame-display.service",
    "photo-frame-manager.service",
    "photo-frame-hdmi-shutdown.service",
    "photo-frame-update-guard.service",
];

/// Options for [`install`].
pub struct InstallOptions<'a> {
    /// Install root, state directory, audit log, and systemd directory.
    pub paths: &'a Paths,
    /// Local release `.deb` path or `https://` URL.
    pub source: &'a str,
    /// Caller-supplied checksum; required for URLs, optional for local files.
    pub expected_sha256: Option<&'a str>,
    /// Trusted signing keys (the compile-time list in production).
    pub trusted_keys: &'a [TrustedKey],
    /// Service names to restart after activation.
    pub services: Services,
    /// Health check configuration.
    pub health: HealthCheck,
    /// Skip systemctl restarts (the health check still runs as configured).
    pub no_restart: bool,
    /// Package manager, systemd, and filesystem backend.
    pub backend: &'a dyn SystemBackend,
}

impl<'a> InstallOptions<'a> {
    /// Test-friendly defaults: no systemctl, no health check.
    pub fn new(
        paths: &'a Paths,
        source: &'a str,
        trusted_keys: &'a [TrustedKey],
        backend: &'a dyn SystemBackend,
    ) -> Self {
        Self {
            paths,
            source,
            expected_sha256: None,
            trusted_keys,
            services: Services::default(),
            health: HealthCheck::skip(),
            no_restart: true,
            backend,
        }
    }
}

/// Result of a successful install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    /// Newly active version.
    pub version: String,
    /// Sequence carried by the package.
    pub sequence: u64,
    /// Trusted key that signed the package.
    pub key_id: String,
    /// Sanitized source label.
    pub source: String,
    /// Release that was active before the install.
    pub previous: Option<String>,
}

/// Result of a successful rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    /// Release that was active before the rollback.
    pub from: Option<String>,
    /// Release now active.
    pub to: String,
}

/// Result of a successful fresh install adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptReport {
    /// Release adopted as current.
    pub version: String,
    /// Sequence recorded for the initial release.
    pub sequence: u64,
}

/// Result of a garbage collection pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// Release versions that were removed.
    pub removed: Vec<String>,
    /// Release versions that remain.
    pub kept: Vec<String>,
}

/// What the boot guard did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardAction {
    /// No pending install.
    Nothing,
    /// Pending install was healthy and is now confirmed.
    Confirmed,
    /// Pending install was unhealthy and the previous release is active.
    RolledBack,
    /// Pending marker pointed at something that was never activated.
    Cleared,
}

impl GuardAction {
    /// Short label for CLI output and the audit log.
    pub fn as_str(&self) -> &'static str {
        match self {
            GuardAction::Nothing => "nothing",
            GuardAction::Confirmed => "confirmed",
            GuardAction::RolledBack => "rolled_back",
            GuardAction::Cleared => "cleared",
        }
    }
}

/// Result of a boot-guard run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardReport {
    /// What happened.
    pub action: GuardAction,
    /// Release the guard acted on.
    pub version: Option<String>,
}

/// One installed release, as shown by `list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Version (release directory name).
    pub version: String,
    /// Absolute path.
    pub path: PathBuf,
    /// Recursive size in bytes.
    pub size: u64,
    /// Whether this is the active release.
    pub current: bool,
    /// Whether this is the recorded fallback release.
    pub previous: bool,
}

/// Result of `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// Persisted state.
    pub state: State,
    /// Version the `current` symlink points at, if it exists.
    pub current_link: Option<String>,
    /// Whether `current` resolves to an existing release directory.
    pub current_link_valid: bool,
    /// Number of installed releases.
    pub release_count: usize,
}

/// Install a verified release package.
pub fn install(options: &InstallOptions) -> Result<InstallReport> {
    let paths = options.paths;
    let backend = options.backend;
    let mut state = State::load(&paths.state_file())?;

    let staging_root = create_staging(paths)?;
    let fetched = fetch_package(options, &staging_root)?;

    let metadata = backend.inspect_package(&fetched.path)?;
    metadata.validate_policy(&host_arch(), state.sequence, state.current.as_deref())?;

    let version = metadata.version.clone();
    let package = metadata.package.clone();

    // Policy checks come after integrity checks but before the package is
    // installed. A bad or old package must leave the device untouched.
    if release_in_use(paths, &state, &version)? {
        return Err(UpdateError::Unsupported(format!(
            "release {} already exists in {}",
            version,
            paths.releases_dir().display()
        )));
    }
    if package_in_use(paths, &state, &package)? {
        return Err(UpdateError::Unsupported(format!(
            "package {} is already referenced by an installed release",
            package
        )));
    }

    // An unreferenced package or directory is left over from a failed attempt.
    // Remove it so the same package can be retried cleanly.
    if backend.package_installed(&package)? {
        backend.purge_package(&package)?;
    }
    if paths.release_dir(&version).exists() {
        remove_release_dir(paths, &version)?;
    }

    if let Err(err) = backend.install_package(&fetched.path) {
        let failure = format!("failed to install package {}: {}", package, err);
        purge_if_installed(backend, &package);
        remove_release_best_effort(paths, &version);
        audit(
            paths,
            &AuditRecord {
                action: "install",
                from: state.current.as_deref(),
                to: Some(&version),
                sequence: Some(metadata.sequence),
                key_id: Some(&fetched.key_id),
                source: Some(&fetched.source),
                result: "failed",
                detail: Some(&failure),
            },
        );
        return Err(UpdateError::Io(failure));
    }

    if let Err(err) = validate_release_dir(paths, &version) {
        let failure = format!("package {} installed an invalid release: {}", package, err);
        cleanup_failed_release(paths, backend, &version, &package);
        audit(
            paths,
            &AuditRecord {
                action: "install",
                from: state.current.as_deref(),
                to: Some(&version),
                sequence: Some(metadata.sequence),
                key_id: Some(&fetched.key_id),
                source: Some(&fetched.source),
                result: "failed",
                detail: Some(&failure),
            },
        );
        return Err(UpdateError::Verification(failure));
    }

    // Record the in-flight install before flipping, so a power loss between
    // the flip and the health check is visible to the boot guard.
    let previous = state.current.clone();
    state.pending = Some(Pending {
        from: previous.clone(),
        to: version.clone(),
        sequence: metadata.sequence,
        key_id: fetched.key_id.clone(),
        source: fetched.source.clone(),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    });
    state.save(&paths.state_file())?;

    let activation = (|| -> Result<()> {
        activate(paths, &version)?;
        reconcile_units(paths, Some(&version))?;
        if !options.no_restart {
            backend.daemon_reload()?;
            restart_services(&options.services, backend)?;
        }
        // `--no-restart` only skips systemctl; an explicitly configured health
        // check still runs so tests can exercise the revert path.
        options.health.check(backend)
    })();

    match activation {
        Ok(()) => {
            state.current = Some(version.clone());
            if let Some(previous) = &previous {
                if previous != &version {
                    state.previous = Some(previous.clone());
                }
            }
            state.last_good = Some(version.clone());
            state.sequence = state.sequence.max(metadata.sequence);
            state.pending = None;
            state.save(&paths.state_file())?;

            audit(
                paths,
                &AuditRecord {
                    action: "install",
                    from: previous.as_deref(),
                    to: Some(&version),
                    sequence: Some(metadata.sequence),
                    key_id: Some(&fetched.key_id),
                    source: Some(&fetched.source),
                    result: "success",
                    detail: None,
                },
            );
            // GC must never turn a good update into a failed one.
            if let Err(err) = gc(paths, backend) {
                eprintln!("warning: failed to garbage-collect old releases: {}", err);
            }

            Ok(InstallReport {
                version,
                sequence: metadata.sequence,
                key_id: fetched.key_id.clone(),
                source: fetched.source.clone(),
                previous,
            })
        }
        Err(err) => {
            let failure = format!("update to {} failed: {}", version, err);
            if let Some(previous) = previous.as_deref() {
                if paths.release_dir(previous).is_dir() {
                    activate(paths, previous)?;
                    if let Err(revert_err) = reconcile_units(paths, Some(previous)) {
                        eprintln!(
                            "warning: failed to reconcile unit links after revert: {}",
                            revert_err
                        );
                    }
                    if !options.no_restart {
                        if let Err(restart_err) = backend.daemon_reload() {
                            eprintln!(
                                "warning: failed to reload systemd after revert: {}",
                                restart_err
                            );
                        }
                        if let Err(restart_err) = restart_services(&options.services, backend) {
                            eprintln!(
                                "warning: failed to restart services after revert: {}",
                                restart_err
                            );
                        }
                    }
                    state.current = Some(previous.to_string());
                    state.pending = None;
                    state.save(&paths.state_file())?;
                    cleanup_failed_release(paths, backend, &version, &package);
                    audit(
                        paths,
                        &AuditRecord {
                            action: "install",
                            from: Some(previous),
                            to: Some(&version),
                            sequence: Some(metadata.sequence),
                            key_id: Some(&fetched.key_id),
                            source: Some(&fetched.source),
                            result: "rolled_back",
                            detail: Some(&failure),
                        },
                    );
                    return Err(add_context(
                        err,
                        &format!("update to {} failed; reverted to {}", version, previous),
                    ));
                }
            }

            // No usable fallback: there was no previous release, so there is
            // no symlink target that can be trusted. Remove it and record the
            // failure rather than leaving a broken release active.
            if let Err(remove_err) = fs::remove_file(paths.current_link()) {
                if remove_err.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "warning: failed to remove {}: {}",
                        paths.current_link().display(),
                        remove_err
                    );
                }
            }
            if let Err(err) = reconcile_units(paths, None) {
                eprintln!("warning: failed to clear unit links: {}", err);
            }
            if !options.no_restart {
                if let Err(err) = backend.daemon_reload() {
                    eprintln!(
                        "warning: failed to reload systemd after failed install: {}",
                        err
                    );
                }
            }
            state.current = None;
            state.pending = None;
            state.save(&paths.state_file())?;
            cleanup_failed_release(paths, backend, &version, &package);
            audit(
                paths,
                &AuditRecord {
                    action: "install",
                    from: None,
                    to: Some(&version),
                    sequence: Some(metadata.sequence),
                    key_id: Some(&fetched.key_id),
                    source: Some(&fetched.source),
                    result: "failed",
                    detail: Some(&failure),
                },
            );
            Err(add_context(
                err,
                &format!(
                    "update to {} failed; no previous release to revert to",
                    version
                ),
            ))
        }
    }
}

/// Validate that an installed release has the expected binaries and units.
fn validate_release_dir(paths: &Paths, version: &str) -> Result<()> {
    let dir = paths.release_dir(version);
    if !dir.is_dir() {
        return Err(UpdateError::Verification(format!(
            "release directory {} was not installed",
            dir.display()
        )));
    }
    for binary in REQUIRED_BINARIES {
        let path = dir.join("bin").join(binary);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(UpdateError::Verification(format!(
                    "release {} binary {} is not a regular file",
                    version, binary
                )))
            }
            Err(err) => {
                return Err(UpdateError::Verification(format!(
                    "release {} is missing required binary {}: {}",
                    version, binary, err
                )))
            }
        }
    }
    for unit in REQUIRED_UNITS {
        let path = dir.join("systemd").join(unit);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(UpdateError::Verification(format!(
                    "release {} unit {} is not a regular file",
                    version, unit
                )))
            }
            Err(err) => {
                return Err(UpdateError::Verification(format!(
                    "release {} is missing required unit {}: {}",
                    version, unit, err
                )))
            }
        }
    }
    Ok(())
}

/// True when a release directory is referenced by the current symlink or by
/// state as an active, fallback, or pending release.
fn release_in_use(paths: &Paths, state: &State, version: &str) -> Result<bool> {
    if state.current.as_deref() == Some(version)
        || state.previous.as_deref() == Some(version)
        || state.last_good.as_deref() == Some(version)
        || current_version(paths)?.as_deref() == Some(version)
    {
        return Ok(true);
    }
    if let Some(pending) = &state.pending {
        if pending.to == version || pending.from.as_deref() == Some(version) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// True when a package name collides with any release referenced by state or
/// the current symlink.
fn package_in_use(paths: &Paths, state: &State, package: &str) -> Result<bool> {
    let mut versions: Vec<String> = Vec::new();
    for version in [
        state.current.as_deref(),
        state.previous.as_deref(),
        state.last_good.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        versions.push(version.to_string());
    }
    if let Some(pending) = &state.pending {
        versions.push(pending.to.clone());
        if let Some(from) = &pending.from {
            versions.push(from.clone());
        }
    }
    if let Some(version) = current_version(paths)? {
        versions.push(version);
    }
    Ok(versions
        .iter()
        .any(|version| release_package_name(version) == package))
}

/// Remove a release directory and flush the releases directory.
fn remove_release_dir(paths: &Paths, version: &str) -> Result<()> {
    let path = paths.release_dir(version);
    match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(UpdateError::Io(format!(
                "failed to remove {}: {}",
                path.display(),
                err
            )))
        }
    }
    if paths.releases_dir().is_dir() {
        sync_dir(&paths.releases_dir())?;
    }
    Ok(())
}

fn remove_release_best_effort(paths: &Paths, version: &str) {
    if let Err(err) = remove_release_dir(paths, version) {
        eprintln!(
            "warning: failed to remove release directory for {}: {}",
            version, err
        );
    }
}

fn purge_if_installed(backend: &dyn SystemBackend, package: &str) {
    match backend.package_installed(package) {
        Ok(true) => {
            if let Err(err) = backend.purge_package(package) {
                eprintln!("warning: failed to purge package {}: {}", package, err);
            }
        }
        Ok(false) => {}
        Err(err) => {
            eprintln!(
                "warning: failed to check whether package {} is installed: {}",
                package, err
            );
        }
    }
}

fn cleanup_failed_release(
    paths: &Paths,
    backend: &dyn SystemBackend,
    version: &str,
    package: &str,
) {
    purge_if_installed(backend, package);
    remove_release_best_effort(paths, version);
}

fn add_context(err: UpdateError, context: &str) -> UpdateError {
    match err {
        UpdateError::Io(message) => UpdateError::Io(format!("{}: {}", context, message)),
        UpdateError::Verification(message) => {
            UpdateError::Verification(format!("{}: {}", context, message))
        }
        UpdateError::Unsupported(message) => {
            UpdateError::Unsupported(format!("{}: {}", context, message))
        }
        UpdateError::Network(message) => UpdateError::Network(format!("{}: {}", context, message)),
        UpdateError::State(message) => UpdateError::State(format!("{}: {}", context, message)),
        UpdateError::Health(message) => UpdateError::Health(format!("{}: {}", context, message)),
        UpdateError::Usage(message) => UpdateError::Usage(format!("{}: {}", context, message)),
    }
}

/// Activate a release by atomically replacing the `current` symlink.
pub fn activate(paths: &Paths, version: &str) -> Result<()> {
    if !is_safe_version(version) {
        return Err(UpdateError::Unsupported(format!(
            "'{}' is not a valid release name",
            version
        )));
    }
    if !paths.release_dir(version).is_dir() {
        return Err(UpdateError::State(format!(
            "release {} is not installed in {}",
            version,
            paths.releases_dir().display()
        )));
    }
    fs::create_dir_all(&paths.root).map_err(|e| {
        UpdateError::Io(format!("failed to create {}: {}", paths.root.display(), e))
    })?;

    let temp_link = paths.root.join(format!(".current-{}", nonce()));
    let _ = fs::remove_file(&temp_link);
    let target = Path::new("releases").join(version);
    symlink(&target, &temp_link).map_err(|e| {
        UpdateError::Io(format!(
            "failed to create temporary symlink {}: {}",
            temp_link.display(),
            e
        ))
    })?;

    if let Err(err) = fs::rename(&temp_link, paths.current_link()) {
        let _ = fs::remove_file(&temp_link);
        return Err(UpdateError::Io(format!(
            "failed to activate release {}: {}",
            version, err
        )));
    }
    sync_dir(&paths.root)?;
    Ok(())
}

/// Version selected by the `current` symlink.
pub fn current_version(paths: &Paths) -> Result<Option<String>> {
    match fs::read_link(paths.current_link()) {
        Ok(target) => Ok(target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(UpdateError::Io(format!(
            "failed to read {}: {}",
            paths.current_link().display(),
            err
        ))),
    }
}

/// Adopt a freshly installed release package as the initial active release.
///
/// This is the internal command called by the release package's `postinst` when
/// no `current` symlink exists yet.
pub fn adopt(
    paths: &Paths,
    backend: &dyn SystemBackend,
    version: &str,
    sequence: u64,
    no_restart: bool,
) -> Result<AdoptReport> {
    if !is_safe_version(version) {
        return Err(UpdateError::Unsupported(format!(
            "'{}' is not a valid release name",
            version
        )));
    }
    let mut state = State::load(&paths.state_file())?;
    if fs::symlink_metadata(paths.current_link()).is_ok() {
        return Err(UpdateError::Unsupported(format!(
            "{} already has a current release; refusing to adopt {}",
            paths.current_link().display(),
            version
        )));
    }
    if sequence < state.sequence {
        return Err(UpdateError::Unsupported(format!(
            "package sequence {} is lower than installed sequence {}; refusing downgrade",
            sequence, state.sequence
        )));
    }
    validate_release_dir(paths, version)?;

    let activation = (|| -> Result<()> {
        activate(paths, version)?;
        reconcile_units(paths, Some(version))?;
        if !no_restart {
            backend.daemon_reload()?;
            restart_services(&Services::default(), backend)?;
        }
        Ok(())
    })();
    if let Err(err) = activation {
        let _ = fs::remove_file(paths.current_link());
        let _ = reconcile_units(paths, None);
        if !no_restart {
            let _ = backend.daemon_reload();
        }
        return Err(err);
    }

    state.current = Some(version.to_string());
    state.previous = None;
    state.last_good = Some(version.to_string());
    state.pending = None;
    state.sequence = sequence;
    state.save(&paths.state_file())?;
    audit(
        paths,
        &AuditRecord {
            action: "adopt",
            from: None,
            to: Some(version),
            sequence: Some(sequence),
            key_id: None,
            source: Some("package"),
            result: "success",
            detail: None,
        },
    );
    Ok(AdoptReport {
        version: version.to_string(),
        sequence,
    })
}

/// Flip back to the recorded previous release.
pub fn rollback(
    paths: &Paths,
    backend: &dyn SystemBackend,
    services: &Services,
    health: &HealthCheck,
    no_restart: bool,
) -> Result<RollbackReport> {
    let mut state = State::load(&paths.state_file())?;
    let target = state.previous.clone().ok_or_else(|| {
        UpdateError::State("no previous release is recorded; nothing to roll back to".to_string())
    })?;
    if !paths.release_dir(&target).is_dir() {
        return Err(UpdateError::State(format!(
            "previous release {} is missing from {}",
            target,
            paths.releases_dir().display()
        )));
    }
    let package = release_package_name(&target);
    if !backend.package_installed(&package)? {
        return Err(UpdateError::State(format!(
            "previous release {} package {} is not installed",
            target, package
        )));
    }
    let from = state.current.clone();
    if from.as_deref() == Some(target.as_str()) {
        return Err(UpdateError::Unsupported(format!(
            "previous release {} is already current",
            target
        )));
    }

    state.pending = Some(Pending {
        from: from.clone(),
        to: target.clone(),
        sequence: state.sequence,
        key_id: String::new(),
        source: "rollback".to_string(),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    });
    state.save(&paths.state_file())?;

    let activation = (|| -> Result<()> {
        activate(paths, &target)?;
        reconcile_units(paths, Some(&target))?;
        if !no_restart {
            backend.daemon_reload()?;
            restart_services(services, backend)?;
        }
        health.check(backend)
    })();

    match activation {
        Ok(()) => {
            state.current = Some(target.clone());
            state.previous = from.clone();
            state.last_good = Some(target.clone());
            state.pending = None;
            state.save(&paths.state_file())?;
            audit(
                paths,
                &AuditRecord {
                    action: "rollback",
                    from: from.as_deref(),
                    to: Some(&target),
                    sequence: None,
                    key_id: None,
                    source: Some("rollback"),
                    result: "success",
                    detail: None,
                },
            );
            Ok(RollbackReport { from, to: target })
        }
        Err(err) => {
            let mut restored = false;
            if let Some(previous) = from.as_deref() {
                if paths.release_dir(previous).is_dir() {
                    activate(paths, previous)?;
                    if let Err(reconcile_err) = reconcile_units(paths, Some(previous)) {
                        eprintln!(
                            "warning: failed to reconcile unit links after failed rollback: {}",
                            reconcile_err
                        );
                    }
                    if !no_restart {
                        if let Err(reload_err) = backend.daemon_reload() {
                            eprintln!(
                                "warning: failed to reload systemd after failed rollback: {}",
                                reload_err
                            );
                        }
                        if let Err(restart_err) = restart_services(services, backend) {
                            eprintln!(
                                "warning: failed to restart services after failed rollback: {}",
                                restart_err
                            );
                        }
                    }
                    restored = true;
                }
            }
            if !restored {
                if let Err(remove_err) = fs::remove_file(paths.current_link()) {
                    if remove_err.kind() != std::io::ErrorKind::NotFound {
                        eprintln!(
                            "warning: failed to remove {}: {}",
                            paths.current_link().display(),
                            remove_err
                        );
                    }
                }
                if let Err(err) = reconcile_units(paths, None) {
                    eprintln!("warning: failed to clear unit links: {}", err);
                }
                if !no_restart {
                    if let Err(err) = backend.daemon_reload() {
                        eprintln!(
                            "warning: failed to reload systemd after failed rollback: {}",
                            err
                        );
                    }
                }
            }
            state.current = if restored { from.clone() } else { None };
            state.pending = None;
            state.save(&paths.state_file())?;
            audit(
                paths,
                &AuditRecord {
                    action: "rollback",
                    from: from.as_deref(),
                    to: Some(&target),
                    sequence: None,
                    key_id: None,
                    source: Some("rollback"),
                    result: "failed",
                    detail: Some(&err.to_string()),
                },
            );
            Err(add_context(
                err,
                &format!("rollback to {} failed its health check", target),
            ))
        }
    }
}

/// Boot guard: confirm or revert an unconfirmed pending install.
pub fn guard(
    paths: &Paths,
    backend: &dyn SystemBackend,
    grace: Duration,
    health: &HealthCheck,
    no_restart: bool,
) -> Result<GuardReport> {
    let mut state = State::load(&paths.state_file())?;
    let pending = match state.pending.clone() {
        Some(pending) => pending,
        None => {
            return Ok(GuardReport {
                action: GuardAction::Nothing,
                version: state.current,
            })
        }
    };

    // `install` writes `pending` before flipping the symlink and only records
    // the new version in `state.current` after the health check. A power loss
    // in between leaves the symlink on the new release while the state file
    // still names the old one, so both sources have to be considered. The
    // symlink is what the services actually run; `state.current` covers the
    // window where it has already been updated.
    let symlink_active = current_version(paths)?.as_deref() == Some(pending.to.as_str());
    let state_active = state.current.as_deref() == Some(pending.to.as_str());

    if !symlink_active && !state_active {
        // The new release never became active (crash before the flip, or an
        // install that reverted itself). Nothing to confirm or undo. The
        // unreferenced package is left for gc.
        state.pending = None;
        state.save(&paths.state_file())?;
        audit(
            paths,
            &AuditRecord {
                action: "guard",
                from: pending.from.as_deref(),
                to: Some(&pending.to),
                sequence: Some(pending.sequence),
                key_id: Some(&pending.key_id),
                source: Some(&pending.source),
                result: "cleared",
                detail: Some("pending release was not active"),
            },
        );
        return Ok(GuardReport {
            action: GuardAction::Cleared,
            version: state.current,
        });
    }

    if !grace.is_zero() {
        std::thread::sleep(grace);
    }

    match health.check(backend) {
        Ok(()) => {
            reconcile_units(paths, Some(&pending.to))?;
            if !no_restart {
                backend.daemon_reload()?;
            }
            // The new release is active. Reconcile state with what is really
            // running, including the previous release it replaced.
            state.current = Some(pending.to.clone());
            if let Some(from) = &pending.from {
                if from != &pending.to {
                    state.previous = Some(from.clone());
                }
            }
            state.pending = None;
            state.last_good = Some(pending.to.clone());
            state.sequence = state.sequence.max(pending.sequence);
            state.save(&paths.state_file())?;
            audit(
                paths,
                &AuditRecord {
                    action: "guard",
                    from: pending.from.as_deref(),
                    to: Some(&pending.to),
                    sequence: Some(pending.sequence),
                    key_id: Some(&pending.key_id),
                    source: Some(&pending.source),
                    result: "confirmed",
                    detail: None,
                },
            );
            Ok(GuardReport {
                action: GuardAction::Confirmed,
                version: Some(pending.to),
            })
        }
        Err(err) => {
            let previous = pending
                .from
                .clone()
                .or_else(|| state.previous.clone())
                .filter(|version| paths.release_dir(version).is_dir());
            if let Some(previous) = previous {
                activate(paths, &previous)?;
                reconcile_units(paths, Some(&previous))?;
                if !no_restart {
                    backend.daemon_reload()?;
                    restart_services(&health.services, backend)?;
                }
                state.current = Some(previous.clone());
                state.previous = Some(pending.to.clone());
                state.pending = None;
                state.save(&paths.state_file())?;
                audit(
                    paths,
                    &AuditRecord {
                        action: "guard",
                        from: Some(&pending.to),
                        to: Some(&previous),
                        sequence: Some(pending.sequence),
                        key_id: Some(&pending.key_id),
                        source: Some(&pending.source),
                        result: "rolled_back",
                        detail: Some(&err.to_string()),
                    },
                );
                Ok(GuardReport {
                    action: GuardAction::RolledBack,
                    version: Some(previous),
                })
            } else {
                state.pending = None;
                state.save(&paths.state_file())?;
                audit(
                    paths,
                    &AuditRecord {
                        action: "guard",
                        from: pending.from.as_deref(),
                        to: Some(&pending.to),
                        sequence: Some(pending.sequence),
                        key_id: Some(&pending.key_id),
                        source: Some(&pending.source),
                        result: "failed",
                        detail: Some(&format!("{}; no previous release available", err)),
                    },
                );
                Err(UpdateError::Health(format!(
                    "release {} is unhealthy and there is no previous release to revert to: {}",
                    pending.to, err
                )))
            }
        }
    }
}

/// Keep `current`, `previous`, `last_good`, pending releases, and the four most
/// recently installed releases, purging old release packages and directories.
pub fn gc(paths: &Paths, backend: &dyn SystemBackend) -> Result<GcReport> {
    let state = State::load(&paths.state_file())?;
    let mut releases = scan_releases(paths)?;
    releases.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| compare_versions(&right.0, &left.0))
    });

    let mut keep: HashSet<String> = HashSet::new();
    if let Some(current) = &state.current {
        keep.insert(current.clone());
    }
    if let Some(previous) = &state.previous {
        keep.insert(previous.clone());
    }
    if let Some(last_good) = &state.last_good {
        keep.insert(last_good.clone());
    }
    if let Some(pending) = &state.pending {
        keep.insert(pending.to.clone());
        if let Some(from) = &pending.from {
            keep.insert(from.clone());
        }
    }
    for (version, _) in releases.iter().take(GC_RECENT_KEEP) {
        keep.insert(version.clone());
    }

    let keep_packages: HashSet<String> = keep
        .iter()
        .map(|version| release_package_name(version))
        .collect();
    for package in backend.installed_packages()? {
        if !is_release_package(&package) || keep_packages.contains(&package) {
            continue;
        }
        backend.purge_package(&package).map_err(|err| {
            UpdateError::Io(format!("failed to purge old package {}: {}", package, err))
        })?;
    }

    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for (version, _) in &releases {
        if keep.contains(version) {
            kept.push(version.clone());
        } else {
            remove_release_dir(paths, version)?;
            removed.push(version.clone());
        }
    }
    Ok(GcReport { removed, kept })
}

/// Installed releases, newest first.
pub fn list_releases(paths: &Paths) -> Result<Vec<ReleaseInfo>> {
    let state = State::load(&paths.state_file())?;
    let current = match &state.current {
        Some(current) => Some(current.clone()),
        None => current_version(paths)?,
    };
    let mut releases = scan_releases(paths)?;
    releases.sort_by(|left, right| {
        compare_versions(&right.0, &left.0).then_with(|| right.0.cmp(&left.0))
    });

    let mut out = Vec::with_capacity(releases.len());
    for (version, _) in releases {
        let path = paths.release_dir(&version);
        let size = dir_size(&path)?;
        out.push(ReleaseInfo {
            current: current.as_deref() == Some(version.as_str()),
            previous: state.previous.as_deref() == Some(version.as_str()),
            version,
            path,
            size,
        });
    }
    Ok(out)
}

/// Report state plus the health of the `current` symlink.
pub fn status(paths: &Paths) -> Result<StatusReport> {
    let state = State::load(&paths.state_file())?;
    let current_link = current_version(paths)?;
    let current_link_valid = current_link
        .as_deref()
        .map(|version| paths.release_dir(version).is_dir())
        .unwrap_or(false);
    let release_count = scan_releases(paths)?.len();
    Ok(StatusReport {
        state,
        current_link,
        current_link_valid,
        release_count,
    })
}

/// The package as verified on local disk, plus provenance for audit.
struct FetchedPackage {
    path: PathBuf,
    /// Downloaded/staged files are removed when the install finishes.
    temporary: Option<PathBuf>,
    key_id: String,
    source: String,
}

impl Drop for FetchedPackage {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary {
            let _ = fs::remove_file(path);
        }
    }
}

fn fetch_package(options: &InstallOptions, staging: &Path) -> Result<FetchedPackage> {
    let source = options.source;
    let lower = source.to_ascii_lowercase();
    if lower.contains("://") {
        if !lower.starts_with("https://") {
            return Err(UpdateError::Unsupported(format!(
                "refusing to install from '{}': only https:// URLs are accepted",
                display_source(source)
            )));
        }
        fetch_remote(
            source,
            options.expected_sha256,
            options.trusted_keys,
            staging,
        )
    } else {
        fetch_local(
            source,
            options.expected_sha256,
            options.trusted_keys,
            staging,
        )
    }
}

fn fetch_local(
    source: &str,
    expected_sha256: Option<&str>,
    trusted_keys: &[TrustedKey],
    staging: &Path,
) -> Result<FetchedPackage> {
    let path = PathBuf::from(source);
    let metadata = fs::metadata(&path).map_err(|e| {
        UpdateError::Io(format!("failed to read package {}: {}", path.display(), e))
    })?;
    if !metadata.is_file() {
        return Err(UpdateError::Verification(format!(
            "package {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_PACKAGE_BYTES {
        return Err(UpdateError::Unsupported(format!(
            "package {} is larger than {} bytes",
            path.display(),
            MAX_PACKAGE_BYTES
        )));
    }

    let sidecar_path = path_with_suffix(&path, ".sha256");
    let signature_path = path_with_suffix(&path, ".sha256.sig");
    let sidecar_bytes = read_small(&sidecar_path, MAX_SIDECAR_BYTES, "checksum sidecar")?;
    let signature_bytes = read_small(&signature_path, MAX_SIGNATURE_BYTES, "signature file")?;
    let verified = verify_signature(trusted_keys, &sidecar_bytes, &signature_bytes)?;
    let sidecar = parse_sidecar(&sidecar_bytes)?;

    // Copy into root-only staging and verify *that* copy. Hashing the original
    // and installing it later would leave a TOCTOU window where the file could
    // be swapped after verification.
    let staged = unique_path(staging, "local");
    copy_limited(&path, &staged, MAX_PACKAGE_BYTES)?;
    let actual = sha256_file(&staged)?;
    if let Err(err) =
        verify_sha256(&sidecar.sha256, &actual, &path.display().to_string()).and_then(|()| {
            match expected_sha256 {
                Some(expected) => {
                    let expected = normalize_sha256(expected)?;
                    verify_sha256(&expected, &actual, "caller-supplied --sha256")
                }
                None => Ok(()),
            }
        })
    {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }

    Ok(FetchedPackage {
        path: staged.clone(),
        temporary: Some(staged),
        key_id: verified.key_id,
        source: display_source(source),
    })
}

fn fetch_remote(
    source: &str,
    expected_sha256: Option<&str>,
    trusted_keys: &[TrustedKey],
    staging: &Path,
) -> Result<FetchedPackage> {
    let expected = expected_sha256.ok_or_else(|| {
        UpdateError::Usage("--sha256 is required when installing from an HTTPS URL".to_string())
    })?;
    let expected = normalize_sha256(expected)?;

    let url = Url::parse(source)
        .map_err(|e| UpdateError::Usage(format!("invalid package URL '{}': {}", source, e)))?;
    if url.scheme() != "https" {
        return Err(UpdateError::Unsupported(format!(
            "refusing to install from '{}': only https:// URLs are accepted",
            source
        )));
    }

    let client = build_client()?;
    let sidecar_bytes = fetch_small(
        &client,
        &url_with_suffix(&url, ".sha256"),
        MAX_SIDECAR_BYTES,
        "checksum sidecar",
    )?;
    let signature_bytes = fetch_small(
        &client,
        &url_with_suffix(&url, ".sha256.sig"),
        MAX_SIGNATURE_BYTES,
        "signature file",
    )?;
    let verified = verify_signature(trusted_keys, &sidecar_bytes, &signature_bytes)?;
    let sidecar = parse_sidecar(&sidecar_bytes)?;

    let path = unique_path(staging, "download");
    download(&client, &url, &path)?;
    let actual = sha256_file(&path)?;
    if let Err(err) = verify_sha256(&sidecar.sha256, &actual, &display_source(source))
        .and_then(|()| verify_sha256(&expected, &actual, "caller-supplied --sha256"))
    {
        let _ = fs::remove_file(&path);
        return Err(err);
    }

    Ok(FetchedPackage {
        path: path.clone(),
        temporary: Some(path),
        key_id: verified.key_id,
        source: display_source(source),
    })
}

fn build_client() -> Result<Client> {
    Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .redirect(Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("refusing to follow a redirect to a non-HTTPS URL")
            } else if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|e| UpdateError::Network(format!("failed to build HTTP client: {}", e)))
}

fn copy_limited(source: &Path, dest: &Path, max: u64) -> Result<()> {
    let result = (|| -> Result<()> {
        let mut input = File::open(source)
            .map_err(|e| UpdateError::Io(format!("failed to open {}: {}", source.display(), e)))?;
        let mut output = File::create(dest)
            .map_err(|e| UpdateError::Io(format!("failed to create {}: {}", dest.display(), e)))?;
        let mut total: u64 = 0;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = input.read(&mut buffer).map_err(|e| {
                UpdateError::Io(format!("failed to read {}: {}", source.display(), e))
            })?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > max {
                return Err(UpdateError::Unsupported(format!(
                    "package {} is larger than {} bytes",
                    source.display(),
                    max
                )));
            }
            output.write_all(&buffer[..read]).map_err(|e| {
                UpdateError::Io(format!("failed to write {}: {}", dest.display(), e))
            })?;
        }
        output
            .sync_all()
            .map_err(|e| UpdateError::Io(format!("failed to flush {}: {}", dest.display(), e)))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

fn download(client: &Client, url: &Url, dest: &Path) -> Result<()> {
    let mut response = client
        .get(url.clone())
        .send()
        .map_err(|e| UpdateError::Network(format!("failed to download {}: {}", url, e)))?;
    if !response.status().is_success() {
        return Err(UpdateError::Network(format!(
            "failed to download {}: HTTP {}",
            url,
            response.status()
        )));
    }
    if let Some(length) = response.content_length() {
        if length > MAX_PACKAGE_BYTES {
            return Err(UpdateError::Unsupported(format!(
                "package at {} is larger than {} bytes",
                url, MAX_PACKAGE_BYTES
            )));
        }
    }

    let mut file = File::create(dest)
        .map_err(|e| UpdateError::Io(format!("failed to create {}: {}", dest.display(), e)))?;
    let mut total: u64 = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|e| UpdateError::Network(format!("failed to download {}: {}", url, e)))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_PACKAGE_BYTES {
            let _ = fs::remove_file(dest);
            return Err(UpdateError::Unsupported(format!(
                "package at {} is larger than {} bytes",
                url, MAX_PACKAGE_BYTES
            )));
        }
        file.write_all(&buffer[..read])
            .map_err(|e| UpdateError::Io(format!("failed to write {}: {}", dest.display(), e)))?;
    }
    file.sync_all()
        .map_err(|e| UpdateError::Io(format!("failed to flush {}: {}", dest.display(), e)))?;
    Ok(())
}

fn fetch_small(client: &Client, url: &Url, max: u64, what: &str) -> Result<Vec<u8>> {
    let mut response = client
        .get(url.clone())
        .send()
        .map_err(|e| UpdateError::Network(format!("failed to fetch {} {}: {}", what, url, e)))?;
    if !response.status().is_success() {
        return Err(UpdateError::Network(format!(
            "failed to fetch {} {}: HTTP {}",
            what,
            url,
            response.status()
        )));
    }
    if let Some(length) = response.content_length() {
        if length > max {
            return Err(UpdateError::Verification(format!(
                "{} at {} is larger than {} bytes",
                what, url, max
            )));
        }
    }
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8 * 1024];
    loop {
        let read = response.read(&mut buffer).map_err(|e| {
            UpdateError::Network(format!("failed to fetch {} {}: {}", what, url, e))
        })?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() as u64 > max {
            return Err(UpdateError::Verification(format!(
                "{} at {} is larger than {} bytes",
                what, url, max
            )));
        }
    }
    Ok(bytes)
}

fn create_staging(paths: &Paths) -> Result<PathBuf> {
    let staging = paths.staging_dir();
    fs::create_dir_all(&staging)
        .map_err(|e| UpdateError::Io(format!("failed to create {}: {}", staging.display(), e)))?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).map_err(|e| {
        UpdateError::Io(format!(
            "failed to set mode on {}: {}",
            staging.display(),
            e
        ))
    })?;
    Ok(staging)
}

fn scan_releases(paths: &Paths) -> Result<Vec<(String, SystemTime)>> {
    let dir = paths.releases_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(UpdateError::Io(format!(
                "failed to read {}: {}",
                dir.display(),
                err
            )))
        }
    };

    let mut releases = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", dir.display(), e)))?;
        let file_type = entry.file_type().map_err(|e| {
            UpdateError::Io(format!(
                "failed to inspect {}: {}",
                entry.path().display(),
                e
            ))
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_version(&name) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        releases.push((name, modified));
    }
    Ok(releases)
}

fn dir_size(path: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| UpdateError::Io(format!("failed to inspect {}: {}", path.display(), e)))?;
    if metadata.file_type().is_file() {
        return Ok(metadata.len());
    }
    if !metadata.file_type().is_dir() {
        return Ok(0);
    }
    let mut total = 0;
    for entry in fs::read_dir(path)
        .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", path.display(), e)))?
    {
        let entry = entry
            .map_err(|e| UpdateError::Io(format!("failed to read {}: {}", path.display(), e)))?;
        total += dir_size(&entry.path())?;
    }
    Ok(total)
}

fn audit(paths: &Paths, record: &AuditRecord) {
    if let Err(err) = append_audit(&paths.log_path, record) {
        eprintln!("warning: failed to append to audit log: {}", err);
    }
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn url_with_suffix(url: &Url, suffix: &str) -> Url {
    let mut next = url.clone();
    next.set_path(&format!("{}{}", url.path(), suffix));
    next
}

fn unique_path(dir: &Path, label: &str) -> PathBuf {
    dir.join(format!("{}-{}", label, nonce()))
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    )
}

/// Strip URL query/fragment so a token cannot reach the audit log or state.
fn display_source(source: &str) -> String {
    source
        .split(['?', '#'])
        .next()
        .unwrap_or(source)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::backend::{FakeBackend, FakeCall};
    use crate::update::keys::TrustedKey;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    struct TestKey {
        signing: SigningKey,
        trusted: TrustedKey,
    }

    fn test_key(id: &'static str, seed: u8) -> TestKey {
        let signing = SigningKey::from_bytes(&[seed; 32]);
        TestKey {
            trusted: TrustedKey {
                id,
                bytes: signing.verifying_key().to_bytes(),
            },
            signing,
        }
    }

    fn keys_of(key: &TestKey) -> &[TrustedKey] {
        std::slice::from_ref(&key.trusted)
    }

    fn push_ssh_string(buffer: &mut Vec<u8>, value: &[u8]) {
        buffer.extend_from_slice(&(value.len() as u32).to_be_bytes());
        buffer.extend_from_slice(value);
    }

    fn ssh_public_key_blob(key: &[u8; 32]) -> Vec<u8> {
        let mut blob = Vec::new();
        push_ssh_string(&mut blob, b"ssh-ed25519");
        push_ssh_string(&mut blob, key);
        blob
    }

    fn ssh_signature_blob(signature: &[u8]) -> Vec<u8> {
        let mut blob = Vec::new();
        push_ssh_string(&mut blob, b"ssh-ed25519");
        push_ssh_string(&mut blob, signature);
        blob
    }

    fn armor_ssh_signature(blob: &[u8]) -> Vec<u8> {
        let encoded = STANDARD.encode(blob);
        let mut out = String::from("-----BEGIN SSH SIGNATURE-----\n");
        for chunk in encoded.as_bytes().chunks(70) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str("-----END SSH SIGNATURE-----\n");
        out.into_bytes()
    }

    fn sign_ssh(key: &TestKey, message: &[u8]) -> Vec<u8> {
        let digest = Sha256::digest(message);
        let mut signed_data = Vec::new();
        signed_data.extend_from_slice(b"SSHSIG");
        push_ssh_string(&mut signed_data, b"photo-frame-update");
        push_ssh_string(&mut signed_data, b"");
        push_ssh_string(&mut signed_data, b"sha256");
        push_ssh_string(&mut signed_data, &digest);
        let signature = key.signing.sign(&signed_data);

        let mut payload = Vec::new();
        payload.extend_from_slice(b"SSHSIG");
        payload.extend_from_slice(&1u32.to_be_bytes());
        push_ssh_string(
            &mut payload,
            &ssh_public_key_blob(&key.signing.verifying_key().to_bytes()),
        );
        push_ssh_string(&mut payload, b"photo-frame-update");
        push_ssh_string(&mut payload, b"");
        push_ssh_string(&mut payload, b"sha256");
        push_ssh_string(&mut payload, &ssh_signature_blob(&signature.to_bytes()));
        armor_ssh_signature(&payload)
    }

    struct TestPackage {
        path: PathBuf,
    }

    fn control_text(
        package: &str,
        version: &str,
        arch: &str,
        sequence: u64,
        min_version: Option<&str>,
    ) -> String {
        let mut text = format!(
            "Package: {}\nVersion: {}\nArchitecture: {}\nX-Photo-Frame-Sequence: {}\n",
            package, version, arch, sequence
        );
        if let Some(min_version) = min_version {
            text.push_str(&format!("X-Photo-Frame-Min-Version: {}\n", min_version));
        }
        text.push_str("Description: test fixture\n");
        text
    }

    fn write_signed_package(
        dir: &Path,
        key: &TestKey,
        filename: &str,
        control: &str,
    ) -> TestPackage {
        let package_path = dir.join(filename);
        fs::write(&package_path, control.as_bytes()).unwrap();
        let hash = sha256_file(&package_path).unwrap();
        let sidecar = format!("{}  {}\n", hash, filename);
        fs::write(path_with_suffix(&package_path, ".sha256"), &sidecar).unwrap();
        let signature = sign_ssh(key, sidecar.as_bytes());
        fs::write(path_with_suffix(&package_path, ".sha256.sig"), signature).unwrap();
        TestPackage { path: package_path }
    }

    fn write_package_with_arch(
        dir: &Path,
        key: &TestKey,
        version: &str,
        sequence: u64,
        min_version: Option<&str>,
        arch: &str,
    ) -> TestPackage {
        let filename = format!("photo-frame-release-{}-{}.deb", version, arch);
        let control = control_text(
            &release_package_name(version),
            version,
            arch,
            sequence,
            min_version,
        );
        write_signed_package(dir, key, &filename, &control)
    }

    fn write_package(
        dir: &Path,
        key: &TestKey,
        version: &str,
        sequence: u64,
        min_version: Option<&str>,
    ) -> TestPackage {
        write_package_with_arch(dir, key, version, sequence, min_version, &host_arch())
    }

    fn other_arch() -> String {
        if host_arch() == "arm64" {
            "amd64".to_string()
        } else {
            "arm64".to_string()
        }
    }

    struct TestEnv {
        _dir: tempfile::TempDir,
        paths: Paths,
        backend: FakeBackend,
    }

    fn test_env() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt");
        let state = dir.path().join("state");
        let log = dir.path().join("log/update.log");
        let systemd = dir.path().join("systemd");
        let paths = Paths::new(root, state)
            .with_log_path(log)
            .with_systemd_dir(systemd);
        let backend = FakeBackend::new(paths.root.clone());
        TestEnv {
            paths,
            backend,
            _dir: dir,
        }
    }

    fn install_package(
        env: &TestEnv,
        key: &TestKey,
        package: &TestPackage,
        health: HealthCheck,
    ) -> Result<InstallReport> {
        let mut options = InstallOptions::new(
            &env.paths,
            package.path.to_str().unwrap(),
            keys_of(key),
            &env.backend,
        );
        options.health = health;
        install(&options)
    }

    fn install_package_with_restarts(
        env: &TestEnv,
        key: &TestKey,
        package: &TestPackage,
        health: HealthCheck,
    ) -> Result<InstallReport> {
        let mut options = InstallOptions::new(
            &env.paths,
            package.path.to_str().unwrap(),
            keys_of(key),
            &env.backend,
        );
        options.health = health;
        options.no_restart = false;
        install(&options)
    }

    fn audit_text(env: &TestEnv) -> String {
        fs::read_to_string(&env.paths.log_path).unwrap_or_default()
    }

    fn assert_standard_unit_links(env: &TestEnv) {
        for unit in REQUIRED_UNITS {
            let stable = env.paths.systemd_dir().join(unit);
            assert_eq!(
                fs::read_link(&stable).unwrap(),
                env.paths.current_link().join("systemd").join(unit),
                "stable link for {}",
                unit
            );
            let wants = env.paths.wants_dir().join(unit);
            assert_eq!(
                fs::read_link(&wants).unwrap(),
                stable,
                "wants link for {}",
                unit
            );
        }
    }

    fn assert_no_unit_links(env: &TestEnv) {
        for unit in REQUIRED_UNITS {
            assert!(env
                .paths
                .systemd_dir()
                .join(unit)
                .symlink_metadata()
                .is_err());
            assert!(env.paths.wants_dir().join(unit).symlink_metadata().is_err());
        }
    }

    #[test]
    fn test_local_install_flips_symlink_and_writes_state() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 42, Some("0.1.0"));

        let report = install_package(&env, &key, &package, HealthCheck::skip()).unwrap();
        assert_eq!(report.version, "0.2.1");
        assert_eq!(report.sequence, 42);
        assert_eq!(report.key_id, "test-2026");

        let target = fs::read_link(env.paths.current_link()).unwrap();
        assert_eq!(target, PathBuf::from("releases/0.2.1"));
        assert!(env
            .paths
            .release_dir("0.2.1")
            .join("bin/photo-frame-manager")
            .is_file());
        let mode = fs::metadata(
            env.paths
                .release_dir("0.2.1")
                .join("bin/photo-frame-update"),
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        assert_standard_unit_links(&env);

        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous, None);
        assert_eq!(state.last_good.as_deref(), Some("0.2.1"));
        assert_eq!(state.sequence, 42);
        assert_eq!(state.pending, None);

        let audit = audit_text(&env);
        assert!(audit.contains("action=install"), "{audit}");
        assert!(audit.contains("result=success"), "{audit}");
        assert!(audit.contains("key_id=test-2026"), "{audit}");

        assert_eq!(fs::read_dir(env.paths.staging_dir()).unwrap().count(), 0);
    }

    #[test]
    fn test_install_with_restarts_daemon_reloads_and_restarts_units() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);

        install_package_with_restarts(&env, &key, &package, HealthCheck::skip()).unwrap();

        let calls = env.backend.calls();
        assert!(calls.contains(&FakeCall::DaemonReload), "{calls:?}");
        assert!(
            calls.contains(&FakeCall::Restart(vec![
                "photo-frame-display.service".to_string(),
                "photo-frame-manager.service".to_string(),
                "photo-frame-hdmi-shutdown.service".to_string(),
            ])),
            "{calls:?}"
        );
        assert!(!calls.iter().any(|call| match call {
            FakeCall::Restart(units) => units
                .iter()
                .any(|unit| unit == "photo-frame-update-guard.service"),
            _ => false,
        }));
    }

    #[test]
    fn test_install_records_previous_release() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));

        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous.as_deref(), Some("0.1.0"));
        assert_eq!(state.sequence, 2);
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );
    }

    #[test]
    fn test_install_rejects_sequence_downgrade() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let newer = write_package(env._dir.path(), &key, "0.2.1", 10, None);
        let older = write_package(env._dir.path(), &key, "0.1.0", 9, None);

        install_package(&env, &key, &newer, HealthCheck::skip()).unwrap();
        env.backend.clear_calls();
        let err = install_package(&env, &key, &older, HealthCheck::skip()).unwrap_err();
        match err {
            UpdateError::Unsupported(message) => assert!(message.contains("refusing downgrade")),
            other => panic!("unexpected error: {other:?}"),
        }

        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.sequence, 10);
        assert!(!env.paths.release_dir("0.1.0").exists());
        assert!(env.backend.calls().is_empty());
    }

    #[test]
    fn test_install_rejects_min_version() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let old = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let new = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.5.0"));

        install_package(&env, &key, &old, HealthCheck::skip()).unwrap();
        let err = install_package(&env, &key, &new, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
    }

    #[test]
    fn test_install_rejects_wrong_arch() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package =
            write_package_with_arch(env._dir.path(), &key, "0.2.1", 1, None, &other_arch());
        let err = install_package(&env, &key, &package, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert!(env.backend.installed().is_empty());
    }

    #[test]
    fn test_install_rejects_wrong_package_name_and_invalid_metadata() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let wrong_name = write_signed_package(
            env._dir.path(),
            &key,
            "photo-frame-release-0.2.1-arm64.deb",
            &control_text("photo-frame-manager", "0.2.1", &host_arch(), 1, None),
        );
        let err = install_package(&env, &key, &wrong_name, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");

        let mut bad_control = control_text(
            &release_package_name("0.2.1"),
            "0.2.1",
            &host_arch(),
            1,
            None,
        );
        bad_control = bad_control
            .lines()
            .filter(|line| !line.starts_with("X-Photo-Frame-Sequence"))
            .collect::<Vec<_>>()
            .join("\n");
        let missing_sequence = write_signed_package(
            env._dir.path(),
            &key,
            "photo-frame-release-0.2.1-bad.deb",
            &bad_control,
        );
        let err = install_package(&env, &key, &missing_sequence, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
        assert!(env.backend.installed().is_empty());
    }

    #[test]
    fn test_install_rejects_bad_signature() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);

        // Tamper with the package after the sidecar was signed.
        let bytes = fs::read(&package.path).unwrap();
        let mut tampered = bytes.clone();
        tampered.extend_from_slice(b"junk");
        fs::write(&package.path, tampered).unwrap();

        let err = install_package(&env, &key, &package, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert!(env.backend.calls().is_empty());
    }

    #[test]
    fn test_install_rejects_unknown_key() {
        let env = test_env();
        let signing_key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &signing_key, "0.2.1", 1, None);
        let other_key = test_key("other-2026", 9);

        let err = install_package(&env, &other_key, &package, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
    }

    #[test]
    fn test_install_rejects_caller_sha256_mismatch() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        let mut options = InstallOptions::new(
            &env.paths,
            package.path.to_str().unwrap(),
            keys_of(&key),
            &env.backend,
        );
        let wrong = "0".repeat(64);
        options.expected_sha256 = Some(&wrong);
        let err = install(&options).unwrap_err();
        match err {
            UpdateError::Verification(message) => assert!(message.contains("--sha256")),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn test_install_rejects_non_https_source() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let mut options = InstallOptions::new(
            &env.paths,
            "http://example.com/photo-frame-release-0.2.1-arm64.deb",
            keys_of(&key),
            &env.backend,
        );
        let hash = "0".repeat(64);
        options.expected_sha256 = Some(&hash);
        let err = install(&options).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
    }

    #[test]
    fn test_install_url_requires_sha256() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let options = InstallOptions::new(
            &env.paths,
            "https://example.com/photo-frame-release-0.2.1-arm64.deb",
            keys_of(&key),
            &env.backend,
        );
        let err = install(&options).unwrap_err();
        assert!(matches!(err, UpdateError::Usage(_)), "{err:?}");
    }

    #[test]
    fn test_install_fails_closed_without_trusted_keys() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        let mut options = InstallOptions::new(
            &env.paths,
            package.path.to_str().unwrap(),
            &[],
            &env.backend,
        );
        options.health = HealthCheck::skip();
        let err = install(&options).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
    }

    #[test]
    fn test_install_package_failure_leaves_current_untouched() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        env.backend.set_fail_install(true);

        let err = install_package(&env, &key, &second, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Io(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert_eq!(state.previous, None);
        assert_eq!(state.pending, None);
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert_eq!(env.backend.installed(), vec![release_package_name("0.1.0")]);
        assert!(audit_text(&env).contains("result=failed"));
    }

    #[test]
    fn test_install_invalid_release_layout_cleans_up() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        env.backend.set_skip_release_layout(true);

        let err = install_package(&env, &key, &package, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert!(env.backend.installed().is_empty());
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current, None);
        assert_eq!(state.pending, None);
        assert!(audit_text(&env).contains("result=failed"));
    }

    #[test]
    fn test_install_reverts_when_unhealthy() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));

        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        let err = install_package(&env, &key, &second, HealthCheck::forced(false)).unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");

        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert_eq!(state.previous, None);
        assert_eq!(state.sequence, 1);
        assert_eq!(state.pending, None);
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert_eq!(env.backend.installed(), vec![release_package_name("0.1.0")]);
        assert!(audit_text(&env).contains("result=rolled_back"));
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_install_revert_reconciles_units_and_restarts() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        env.backend.clear_calls();

        let err = install_package_with_restarts(&env, &key, &second, HealthCheck::forced(false))
            .unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");
        let calls = env.backend.calls();
        assert!(calls.contains(&FakeCall::Purge(release_package_name("0.2.1"))));
        let restarts = calls
            .iter()
            .filter(|call| matches!(call, FakeCall::Restart(_)))
            .count();
        assert!(restarts >= 2, "{calls:?}");
        let reloads = calls
            .iter()
            .filter(|call| matches!(call, FakeCall::DaemonReload))
            .count();
        assert!(reloads >= 2, "{calls:?}");
    }

    #[test]
    fn test_install_without_previous_clears_current_on_failure() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        let err = install_package(&env, &key, &package, HealthCheck::forced(false)).unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert!(env.backend.installed().is_empty());
        assert_no_unit_links(&env);
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current, None);
        assert_eq!(state.pending, None);
        assert!(audit_text(&env).contains("result=failed"));
    }

    #[test]
    fn test_install_retries_after_unhealthy_rollback() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));

        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        assert!(install_package(&env, &key, &second, HealthCheck::forced(false)).is_err());

        let report = install_package(&env, &key, &second, HealthCheck::forced(true)).unwrap();
        assert_eq!(report.version, "0.2.1");
        assert_eq!(report.previous.as_deref(), Some("0.1.0"));
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous.as_deref(), Some("0.1.0"));
        assert_eq!(state.sequence, 2);
    }

    #[test]
    fn test_install_replaces_unreferenced_stale_release() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));

        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        let stale = env.paths.release_dir("0.2.1");
        fs::create_dir_all(stale.join("bin")).unwrap();
        fs::write(stale.join("stale-marker"), b"left over").unwrap();

        let report = install_package(&env, &key, &second, HealthCheck::skip()).unwrap();
        assert_eq!(report.version, "0.2.1");
        assert!(!stale.join("stale-marker").exists());
        assert!(stale.join("bin/photo-frame-manager").is_file());
    }

    #[test]
    fn test_install_purges_unreferenced_stale_package_before_retry() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        env.backend.seed_release("0.2.1");
        env.backend.clear_calls();

        let report = install_package(&env, &key, &package, HealthCheck::skip()).unwrap();
        assert_eq!(report.version, "0.2.1");
        let calls = env.backend.calls();
        let purge_position = calls
            .iter()
            .position(|call| *call == FakeCall::Purge(release_package_name("0.2.1")))
            .expect("stale package should be purged");
        let install_position = calls
            .iter()
            .position(|call| matches!(call, FakeCall::Install(_)))
            .expect("package should be installed");
        assert!(purge_position < install_position, "{calls:?}");
    }

    #[test]
    fn test_install_existing_version_is_rejected() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        install_package(&env, &key, &package, HealthCheck::skip()).unwrap();
        env.backend.clear_calls();
        let err = install_package(&env, &key, &package, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert!(env.backend.calls().is_empty());
        assert_eq!(env.backend.installed(), vec![release_package_name("0.2.1")]);
    }

    #[test]
    fn test_install_does_not_replace_previous_release() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        let retry_previous = write_package(env._dir.path(), &key, "0.1.0", 3, None);
        let err = install_package(&env, &key, &retry_previous, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert!(env
            .paths
            .release_dir("0.1.0")
            .join("bin/photo-frame-manager")
            .is_file());
    }

    #[test]
    fn test_install_daemon_reload_failure_reverts_to_previous() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        env.backend.set_fail_daemon_reload(true);

        let err =
            install_package_with_restarts(&env, &key, &second, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        assert_eq!(env.backend.installed(), vec![release_package_name("0.1.0")]);
        assert!(!env.paths.release_dir("0.2.1").exists());
        assert!(audit_text(&env).contains("result=rolled_back"));
    }

    #[test]
    fn test_install_restart_failure_reverts_to_previous() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        env.backend.set_fail_restart(true);

        let err =
            install_package_with_restarts(&env, &key, &second, HealthCheck::skip()).unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        assert_eq!(env.backend.installed(), vec![release_package_name("0.1.0")]);
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.pending, None);
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn test_install_gc_failure_is_only_a_warning() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let package = write_package(env._dir.path(), &key, "0.2.1", 1, None);
        env.backend
            .add_installed_package("photo-frame-release-orphan");
        env.backend.set_fail_purge(true);

        let report = install_package(&env, &key, &package, HealthCheck::skip()).unwrap();
        assert_eq!(report.version, "0.2.1");
        assert!(env
            .backend
            .installed()
            .contains(&"photo-frame-release-orphan".to_string()));
        assert!(audit_text(&env).contains("result=success"));
    }

    fn seed_release(env: &TestEnv, version: &str) {
        env.backend.seed_release(version);
    }

    fn seed_pending(env: &TestEnv, current: &str, previous: Option<&str>, sequence: u64) {
        seed_release(env, current);
        if let Some(previous) = previous {
            seed_release(env, previous);
        }
        activate(&env.paths, current).unwrap();
        let state = State {
            current: Some(current.to_string()),
            previous: previous.map(|value| value.to_string()),
            last_good: previous.map(|value| value.to_string()),
            pending: Some(Pending {
                from: previous.map(|value| value.to_string()),
                to: current.to_string(),
                sequence,
                key_id: "test-2026".to_string(),
                source: "/tmp/photo-frame-release.deb".to_string(),
                started_at: "2026-10-26T00:00:00Z".to_string(),
            }),
            sequence: sequence.saturating_sub(1),
        };
        state.save(&env.paths.state_file()).unwrap();
    }

    fn seed_pending_flipped(env: &TestEnv, to: &str, from: &str, sequence: u64) {
        // Power loss after the symlink flip but before `state.current` was
        // updated: the symlink is on `to`, the state file still says `from`.
        seed_release(env, to);
        seed_release(env, from);
        activate(&env.paths, to).unwrap();
        let state = State {
            current: Some(from.to_string()),
            previous: None,
            last_good: Some(from.to_string()),
            pending: Some(Pending {
                from: Some(from.to_string()),
                to: to.to_string(),
                sequence,
                key_id: "test-2026".to_string(),
                source: "/tmp/photo-frame-release.deb".to_string(),
                started_at: "2026-10-26T00:00:00Z".to_string(),
            }),
            sequence: sequence.saturating_sub(1),
        };
        state.save(&env.paths.state_file()).unwrap();
    }

    #[test]
    fn test_rollback_activates_previous_release() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        let report = rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::skip(),
            true,
        )
        .unwrap();
        assert_eq!(report.from.as_deref(), Some("0.2.1"));
        assert_eq!(report.to, "0.1.0");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert_eq!(state.previous.as_deref(), Some("0.2.1"));
        assert_eq!(state.last_good.as_deref(), Some("0.1.0"));
        assert_eq!(state.sequence, 2);
        assert!(audit_text(&env).contains("action=rollback"));
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_rollback_with_restarts_reconciles_units() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();
        env.backend.clear_calls();

        rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::skip(),
            false,
        )
        .unwrap();
        let calls = env.backend.calls();
        assert!(calls.contains(&FakeCall::DaemonReload), "{calls:?}");
        assert!(
            calls.contains(&FakeCall::Restart(vec![
                "photo-frame-display.service".to_string(),
                "photo-frame-manager.service".to_string(),
                "photo-frame-hdmi-shutdown.service".to_string(),
            ])),
            "{calls:?}"
        );
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_rollback_without_previous_errors() {
        let env = test_env();
        let err = rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::skip(),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, UpdateError::State(_)), "{err:?}");
    }

    #[test]
    fn test_rollback_requires_previous_release_dir_and_package() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        env.backend
            .purge_package(&release_package_name("0.1.0"))
            .unwrap();
        let err = rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::skip(),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, UpdateError::State(_)), "{err:?}");

        env.backend
            .add_installed_package(&release_package_name("0.1.0"));
        fs::remove_dir_all(env.paths.release_dir("0.1.0")).unwrap();
        let err = rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::skip(),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, UpdateError::State(_)), "{err:?}");
    }

    #[test]
    fn test_rollback_failure_restores_active_release() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, None);
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        let err = rollback(
            &env.paths,
            &env.backend,
            &Services::default(),
            &HealthCheck::forced(false),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, UpdateError::Health(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous.as_deref(), Some("0.1.0"));
        assert_eq!(state.pending, None);
        assert!(audit_text(&env).contains("action=rollback"));
        assert!(audit_text(&env).contains("result=failed"));
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_gc_keeps_current_previous_and_four_recent() {
        let env = test_env();
        for index in 1..=8 {
            seed_release(&env, &format!("0.0.{}", index));
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = State {
            current: Some("0.0.1".to_string()),
            previous: Some("0.0.2".to_string()),
            last_good: Some("0.0.1".to_string()),
            pending: None,
            sequence: 8,
        };
        state.save(&env.paths.state_file()).unwrap();

        let report = gc(&env.paths, &env.backend).unwrap();
        let mut removed = report.removed.clone();
        removed.sort();
        assert_eq!(removed, vec!["0.0.3".to_string(), "0.0.4".to_string()]);
        for version in ["0.0.1", "0.0.2", "0.0.5", "0.0.6", "0.0.7", "0.0.8"] {
            assert!(
                env.paths.release_dir(version).is_dir(),
                "{} missing",
                version
            );
            assert!(env
                .backend
                .installed()
                .contains(&release_package_name(version)));
        }
        for version in ["0.0.3", "0.0.4"] {
            assert!(!env.paths.release_dir(version).exists(), "{} kept", version);
            assert!(
                !env.backend
                    .installed()
                    .contains(&release_package_name(version)),
                "{} package kept",
                version
            );
        }
    }

    #[test]
    fn test_gc_keeps_last_good_package() {
        let env = test_env();
        for index in 1..=8 {
            seed_release(&env, &format!("0.0.{}", index));
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = State {
            current: Some("0.0.8".to_string()),
            previous: Some("0.0.7".to_string()),
            last_good: Some("0.0.1".to_string()),
            pending: None,
            sequence: 8,
        };
        state.save(&env.paths.state_file()).unwrap();

        let report = gc(&env.paths, &env.backend).unwrap();
        let mut removed = report.removed.clone();
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "0.0.2".to_string(),
                "0.0.3".to_string(),
                "0.0.4".to_string()
            ]
        );
        assert!(env.paths.release_dir("0.0.1").is_dir());
        assert!(env
            .backend
            .installed()
            .contains(&release_package_name("0.0.1")));
    }

    #[test]
    fn test_gc_purges_orphan_release_packages_only() {
        let env = test_env();
        env.backend
            .add_installed_package("photo-frame-release-orphan");
        env.backend.add_installed_package("photo-frame-manager");
        env.backend.add_installed_package("imagemagick");

        let report = gc(&env.paths, &env.backend).unwrap();
        assert!(report.removed.is_empty());
        assert_eq!(
            env.backend.installed(),
            vec!["imagemagick".to_string(), "photo-frame-manager".to_string()]
        );
        assert!(env
            .backend
            .calls()
            .contains(&FakeCall::Purge("photo-frame-release-orphan".to_string())));
    }

    #[test]
    fn test_gc_on_empty_root() {
        let env = test_env();
        let report = gc(&env.paths, &env.backend).unwrap();
        assert!(report.removed.is_empty());
        assert!(report.kept.is_empty());
    }

    #[test]
    fn test_activate_rejects_missing_release() {
        let env = test_env();
        let err = activate(&env.paths, "0.1.0").unwrap_err();
        assert!(matches!(err, UpdateError::State(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
    }

    #[test]
    fn test_guard_confirms_healthy_pending() {
        let env = test_env();
        seed_pending(&env, "0.2.1", Some("0.1.0"), 7);
        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(true),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::Confirmed);
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.pending, None);
        assert_eq!(state.last_good.as_deref(), Some("0.2.1"));
        assert_eq!(state.sequence, 7);
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert!(audit_text(&env).contains("result=confirmed"));
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_guard_rolls_back_unhealthy_pending() {
        let env = test_env();
        seed_pending(&env, "0.2.1", Some("0.1.0"), 7);
        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(false),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::RolledBack);
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert_eq!(state.previous.as_deref(), Some("0.2.1"));
        assert_eq!(state.pending, None);
        assert!(audit_text(&env).contains("result=rolled_back"));
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_guard_rollback_with_restarts_reconciles_and_restarts_units() {
        let env = test_env();
        seed_pending(&env, "0.2.1", Some("0.1.0"), 7);
        env.backend.clear_calls();
        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(false),
            false,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::RolledBack);
        let calls = env.backend.calls();
        assert!(calls.contains(&FakeCall::DaemonReload), "{calls:?}");
        assert!(
            calls.contains(&FakeCall::Restart(vec![
                "photo-frame-display.service".to_string(),
                "photo-frame-manager.service".to_string(),
                "photo-frame-hdmi-shutdown.service".to_string(),
            ])),
            "{calls:?}"
        );
        assert_standard_unit_links(&env);
    }

    #[test]
    fn test_guard_confirms_after_power_loss_between_flip_and_confirm() {
        let env = test_env();
        seed_pending_flipped(&env, "0.2.1", "0.1.0", 7);

        // Precondition: the symlink is on the new release while the state file
        // still names the old one.
        assert_eq!(
            current_version(&env.paths).unwrap().as_deref(),
            Some("0.2.1")
        );
        assert_eq!(
            State::load(&env.paths.state_file())
                .unwrap()
                .current
                .as_deref(),
            Some("0.1.0")
        );

        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(true),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::Confirmed);
        assert_eq!(report.version.as_deref(), Some("0.2.1"));

        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous.as_deref(), Some("0.1.0"));
        assert_eq!(state.last_good.as_deref(), Some("0.2.1"));
        assert_eq!(state.sequence, 7);
        assert_eq!(state.pending, None);
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );
        assert!(audit_text(&env).contains("result=confirmed"));
    }

    #[test]
    fn test_guard_rolls_back_after_power_loss_between_flip_and_confirm() {
        let env = test_env();
        seed_pending_flipped(&env, "0.2.1", "0.1.0", 7);
        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(false),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::RolledBack);
        assert_eq!(report.version.as_deref(), Some("0.1.0"));

        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert_eq!(state.previous.as_deref(), Some("0.2.1"));
        assert_eq!(state.pending, None);
        assert_eq!(state.sequence, 6);
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.1.0")
        );
        assert!(audit_text(&env).contains("result=rolled_back"));
    }

    #[test]
    fn test_guard_clears_stale_pending() {
        let env = test_env();
        seed_release(&env, "0.1.0");
        activate(&env.paths, "0.1.0").unwrap();
        let state = State {
            current: Some("0.1.0".to_string()),
            previous: None,
            last_good: Some("0.1.0".to_string()),
            pending: Some(Pending {
                from: Some("0.1.0".to_string()),
                to: "0.2.1".to_string(),
                sequence: 7,
                key_id: "test-2026".to_string(),
                source: "/tmp/photo-frame-release.deb".to_string(),
                started_at: "2026-10-26T00:00:00Z".to_string(),
            }),
            sequence: 6,
        };
        state.save(&env.paths.state_file()).unwrap();

        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::forced(false),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::Cleared);
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.pending, None);
        assert_eq!(state.current.as_deref(), Some("0.1.0"));
        assert!(audit_text(&env).contains("result=cleared"));
    }

    #[test]
    fn test_guard_without_pending_does_nothing() {
        let env = test_env();
        let report = guard(
            &env.paths,
            &env.backend,
            Duration::ZERO,
            &HealthCheck::skip(),
            true,
        )
        .unwrap();
        assert_eq!(report.action, GuardAction::Nothing);
        assert!(!env.paths.log_path.exists());
    }

    #[test]
    fn test_adopt_fresh_release() {
        let env = test_env();
        env.backend.create_release_layout("0.2.1");
        let report = adopt(&env.paths, &env.backend, "0.2.1", 42, true).unwrap();
        assert_eq!(report.version, "0.2.1");
        assert_eq!(report.sequence, 42);
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );
        assert_standard_unit_links(&env);
        let state = State::load(&env.paths.state_file()).unwrap();
        assert_eq!(state.current.as_deref(), Some("0.2.1"));
        assert_eq!(state.previous, None);
        assert_eq!(state.last_good.as_deref(), Some("0.2.1"));
        assert_eq!(state.pending, None);
        assert_eq!(state.sequence, 42);
        let audit = audit_text(&env);
        assert!(audit.contains("action=adopt"), "{audit}");
        assert!(audit.contains("result=success"), "{audit}");
        assert!(env.backend.calls().is_empty());
    }

    #[test]
    fn test_adopt_with_restarts_reloads_and_starts_services() {
        let env = test_env();
        env.backend.create_release_layout("0.2.1");
        adopt(&env.paths, &env.backend, "0.2.1", 42, false).unwrap();
        let calls = env.backend.calls();
        assert!(calls.contains(&FakeCall::DaemonReload), "{calls:?}");
        assert!(
            calls.contains(&FakeCall::Restart(vec![
                "photo-frame-display.service".to_string(),
                "photo-frame-manager.service".to_string(),
                "photo-frame-hdmi-shutdown.service".to_string(),
            ])),
            "{calls:?}"
        );
    }

    #[test]
    fn test_adopt_rejects_missing_release_and_invalid_layout() {
        let env = test_env();
        let err = adopt(&env.paths, &env.backend, "0.2.1", 1, true).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert_no_unit_links(&env);

        let dir = env.paths.release_dir("0.2.2");
        fs::create_dir_all(dir.join("bin")).unwrap();
        for binary in REQUIRED_BINARIES {
            fs::write(dir.join("bin").join(binary), b"stub").unwrap();
        }
        let err = adopt(&env.paths, &env.backend, "0.2.2", 2, true).unwrap_err();
        assert!(matches!(err, UpdateError::Verification(_)), "{err:?}");
        assert!(!env.paths.current_link().exists());
        assert!(!env.paths.log_path.exists());
    }

    #[test]
    fn test_adopt_rejects_existing_current_and_sequence_floor() {
        let env = test_env();
        env.backend.create_release_layout("0.2.1");
        adopt(&env.paths, &env.backend, "0.2.1", 10, true).unwrap();
        env.backend.create_release_layout("0.2.2");
        let err = adopt(&env.paths, &env.backend, "0.2.2", 11, true).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env.paths.current_link()).unwrap(),
            PathBuf::from("releases/0.2.1")
        );

        let env2 = test_env();
        let state = State {
            current: None,
            previous: None,
            last_good: None,
            pending: None,
            sequence: 100,
        };
        state.save(&env2.paths.state_file()).unwrap();
        env2.backend.create_release_layout("0.2.1");
        let err = adopt(&env2.paths, &env2.backend, "0.2.1", 50, true).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");

        // A dangling `current` symlink still marks an existing install; adopt
        // must not overwrite it as if this were a fresh package install.
        let env3 = test_env();
        env3.backend.create_release_layout("0.2.1");
        fs::create_dir_all(&env3.paths.root).unwrap();
        symlink("releases/missing", env3.paths.current_link()).unwrap();
        let err = adopt(&env3.paths, &env3.backend, "0.2.1", 1, true).unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert_eq!(
            fs::read_link(env3.paths.current_link()).unwrap(),
            PathBuf::from("releases/missing")
        );
    }

    #[test]
    fn test_list_and_status() {
        let env = test_env();
        let key = test_key("test-2026", 7);
        let first = write_package(env._dir.path(), &key, "0.1.0", 1, None);
        let second = write_package(env._dir.path(), &key, "0.2.1", 2, Some("0.1.0"));
        install_package(&env, &key, &first, HealthCheck::skip()).unwrap();
        install_package(&env, &key, &second, HealthCheck::skip()).unwrap();

        let releases = list_releases(&env.paths).unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].version, "0.2.1");
        assert!(releases[0].current);
        assert!(releases[1].previous);
        assert!(releases[0].size > 0);

        let report = status(&env.paths).unwrap();
        assert_eq!(report.state.current.as_deref(), Some("0.2.1"));
        assert_eq!(report.current_link.as_deref(), Some("0.2.1"));
        assert!(report.current_link_valid);
        assert_eq!(report.release_count, 2);
    }

    #[test]
    fn test_activate_rejects_unsafe_version() {
        let env = test_env();
        let err = activate(&env.paths, "../etc").unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
    }

    #[test]
    fn test_display_source_strips_query() {
        assert_eq!(
            display_source("https://example.com/release.deb?token=secret#x"),
            "https://example.com/release.deb"
        );
        assert_eq!(
            display_source("/tmp/photo-frame-release.deb"),
            "/tmp/photo-frame-release.deb"
        );
    }
}
