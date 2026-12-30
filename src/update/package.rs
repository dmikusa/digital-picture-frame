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

//! Metadata of a signed `photo-frame-release-*` Debian package.
//!
//! The release package name is unique per version, so installing a new release
//! never upgrades or removes the old package. The updater reads the control
//! fields with `dpkg-deb -f`, validates them before installing anything, and
//! uses the custom `X-Photo-Frame-*` fields for the anti-rollback floor and
//! minimum-version policy.

use crate::update::{compare_versions, is_safe_version, Result, UpdateError};
use std::cmp::Ordering;
use std::collections::HashMap;

/// Prefix of every release package name.
pub const RELEASE_PACKAGE_PREFIX: &str = "photo-frame-release-";
/// Custom control field carrying the monotonic sequence.
pub const SEQUENCE_FIELD: &str = "X-Photo-Frame-Sequence";
/// Custom control field carrying the optional minimum installed version.
pub const MIN_VERSION_FIELD: &str = "X-Photo-Frame-Min-Version";

/// The release package's control metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageMetadata {
    /// Debian package name (`photo-frame-release-<sanitized-version>`).
    pub package: String,
    /// Full release version, also the release directory name.
    pub version: String,
    /// Debian architecture (`arm64` or `amd64`).
    pub architecture: String,
    /// Monotonic anti-rollback sequence from `X-Photo-Frame-Sequence`.
    pub sequence: u64,
    /// Optional minimum version from `X-Photo-Frame-Min-Version`.
    pub min_version: Option<String>,
}

impl PackageMetadata {
    /// Parse the output of `dpkg-deb -f <package.deb>`.
    pub fn parse_control(text: &str) -> Result<PackageMetadata> {
        let mut fields: HashMap<String, String> = HashMap::new();
        for raw in text.lines() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
                // Continuation lines belong to multiline fields such as
                // Description; none of the fields we read are multiline.
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            fields
                .entry(name.trim().to_ascii_lowercase())
                .or_insert_with(|| value.trim().to_string());
        }

        let package = required_field(&fields, "package", "Package")?;
        let version = required_field(&fields, "version", "Version")?;
        let architecture = required_field(&fields, "architecture", "Architecture")?;
        let sequence_raw = required_field(
            &fields,
            &SEQUENCE_FIELD.to_ascii_lowercase(),
            SEQUENCE_FIELD,
        )?;
        let sequence = sequence_raw.parse::<u64>().map_err(|_| {
            UpdateError::Verification(format!(
                "package {} has an invalid {} field '{}'",
                package, SEQUENCE_FIELD, sequence_raw
            ))
        })?;
        let min_version = fields
            .get(&MIN_VERSION_FIELD.to_ascii_lowercase())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        Ok(PackageMetadata {
            package,
            version,
            architecture,
            sequence,
            min_version,
        })
    }

    /// Structural checks that do not depend on the host or installed state.
    pub fn validate_basics(&self) -> Result<()> {
        if !self.package.starts_with(RELEASE_PACKAGE_PREFIX) {
            return Err(UpdateError::Unsupported(format!(
                "package '{}' is not a photo-frame release package (expected prefix '{}')",
                self.package, RELEASE_PACKAGE_PREFIX
            )));
        }
        if !is_safe_version(&self.version) {
            return Err(UpdateError::Unsupported(format!(
                "package version '{}' is not a safe release name",
                self.version
            )));
        }
        let expected = release_package_name(&self.version);
        if self.package != expected {
            return Err(UpdateError::Unsupported(format!(
                "package name '{}' does not match version '{}' (expected '{}')",
                self.package, self.version, expected
            )));
        }
        if let Some(min_version) = &self.min_version {
            if !is_safe_version(min_version) {
                return Err(UpdateError::Unsupported(format!(
                    "package min_version '{}' is not a valid version",
                    min_version
                )));
            }
        }
        if !matches!(self.architecture.as_str(), "arm64" | "amd64") {
            return Err(UpdateError::Unsupported(format!(
                "package targets unsupported architecture '{}'; expected arm64 or amd64",
                self.architecture
            )));
        }
        Ok(())
    }

    /// Check the package against the host architecture and installed state.
    pub fn validate_policy(
        &self,
        expected_arch: &str,
        installed_sequence: u64,
        current_version: Option<&str>,
    ) -> Result<()> {
        self.validate_basics()?;
        if self.architecture != expected_arch {
            return Err(UpdateError::Unsupported(format!(
                "package targets architecture '{}', this system requires '{}'",
                self.architecture, expected_arch
            )));
        }
        if self.sequence < installed_sequence {
            return Err(UpdateError::Unsupported(format!(
                "package sequence {} is lower than installed sequence {}; refusing downgrade",
                self.sequence, installed_sequence
            )));
        }
        if let (Some(min_version), Some(current)) = (self.min_version.as_deref(), current_version) {
            if compare_versions(current, min_version) == Ordering::Less {
                return Err(UpdateError::Unsupported(format!(
                    "package requires at least version {}, but {} is installed",
                    min_version, current
                )));
            }
        }
        Ok(())
    }
}

fn required_field(fields: &HashMap<String, String>, key: &str, label: &str) -> Result<String> {
    let value = fields.get(key).map(|value| value.trim()).unwrap_or("");
    if value.is_empty() {
        return Err(UpdateError::Verification(format!(
            "package control metadata is missing {}",
            label
        )));
    }
    Ok(value.to_string())
}

/// Debian package name for a release version.
pub fn release_package_name(version: &str) -> String {
    format!(
        "{}{}",
        RELEASE_PACKAGE_PREFIX,
        sanitize_package_version(version)
    )
}

/// Map a release version to the subset allowed in a Debian package name.
///
/// Debian package names are lowercase and limited to `[a-z0-9.+-]`. The suffix
/// must start with an alphanumeric character, so a leading non-alphanumeric
/// gets a `v` prefix. `scripts/build-release-deb.sh` implements the same rule.
pub(crate) fn sanitize_package_version(version: &str) -> String {
    let mut cleaned = String::with_capacity(version.len() + 1);
    for ch in version.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '.' | '+' | '-')
        {
            cleaned.push(lower);
        } else {
            cleaned.push('-');
        }
    }
    if !cleaned
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        cleaned.insert(0, 'v');
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROL: &str = "\
Package: photo-frame-release-0.2.0-abc1234
Version: 0.2.0-abc1234
Architecture: arm64
Maintainer: Daniel Mikusa <dan@mikusa.com>
Depends: photo-frame-manager, imagemagick, libdrm2, libegl1, libgbm1
X-Photo-Frame-Sequence: 2000
X-Photo-Frame-Min-Version: 0.1.0
Description: Photo Frame release 0.2.0-abc1234
 Signed runtime files for the photo frame.
";

    #[test]
    fn test_parse_control() {
        let metadata = PackageMetadata::parse_control(CONTROL).unwrap();
        assert_eq!(metadata.package, "photo-frame-release-0.2.0-abc1234");
        assert_eq!(metadata.version, "0.2.0-abc1234");
        assert_eq!(metadata.architecture, "arm64");
        assert_eq!(metadata.sequence, 2000);
        assert_eq!(metadata.min_version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn test_parse_control_without_optional_min_version() {
        let control = CONTROL
            .lines()
            .filter(|line| !line.starts_with("X-Photo-Frame-Min-Version"))
            .collect::<Vec<_>>()
            .join("\n");
        let metadata = PackageMetadata::parse_control(&control).unwrap();
        assert_eq!(metadata.min_version, None);
    }

    #[test]
    fn test_parse_control_rejects_missing_or_invalid_fields() {
        let missing_seq = CONTROL
            .lines()
            .filter(|line| !line.starts_with("X-Photo-Frame-Sequence"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            PackageMetadata::parse_control(&missing_seq).unwrap_err(),
            UpdateError::Verification(_)
        ));

        let bad_seq = CONTROL.replace(
            "X-Photo-Frame-Sequence: 2000",
            "X-Photo-Frame-Sequence: nope",
        );
        assert!(matches!(
            PackageMetadata::parse_control(&bad_seq).unwrap_err(),
            UpdateError::Verification(_)
        ));

        let missing_package = CONTROL
            .lines()
            .filter(|line| !line.starts_with("Package:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            PackageMetadata::parse_control(&missing_package).unwrap_err(),
            UpdateError::Verification(_)
        ));
    }

    #[test]
    fn test_release_package_name_sanitizes() {
        assert_eq!(
            release_package_name("0.2.0-RC1"),
            "photo-frame-release-0.2.0-rc1"
        );
        assert_eq!(
            release_package_name("0.2.0_build+5"),
            "photo-frame-release-0.2.0-build+5"
        );
        assert_eq!(
            release_package_name(".hidden"),
            "photo-frame-release-v.hidden"
        );
    }

    #[test]
    fn test_validate_basics() {
        let metadata = PackageMetadata::parse_control(CONTROL).unwrap();
        assert!(metadata.validate_basics().is_ok());

        let mut wrong_prefix = metadata.clone();
        wrong_prefix.package = "photo-frame-manager".to_string();
        assert!(matches!(
            wrong_prefix.validate_basics().unwrap_err(),
            UpdateError::Unsupported(_)
        ));

        let mut mismatch = metadata.clone();
        mismatch.version = "0.2.0-other".to_string();
        assert!(matches!(
            mismatch.validate_basics().unwrap_err(),
            UpdateError::Unsupported(_)
        ));

        let mut unsafe_version = metadata.clone();
        unsafe_version.version = "../0.2.0".to_string();
        unsafe_version.package = release_package_name(&unsafe_version.version);
        assert!(matches!(
            unsafe_version.validate_basics().unwrap_err(),
            UpdateError::Unsupported(_)
        ));

        let mut bad_arch = metadata.clone();
        bad_arch.architecture = "aarch64".to_string();
        assert!(matches!(
            bad_arch.validate_basics().unwrap_err(),
            UpdateError::Unsupported(_)
        ));
    }

    #[test]
    fn test_validate_policy_sequence_and_arch() {
        let mut metadata = PackageMetadata::parse_control(CONTROL).unwrap();
        assert!(metadata
            .validate_policy("arm64", 2000, Some("0.1.0"))
            .is_ok());

        let err = metadata
            .validate_policy("amd64", 2000, Some("0.1.0"))
            .unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");

        let err = metadata
            .validate_policy("arm64", 2001, Some("0.1.0"))
            .unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("refusing downgrade"));

        metadata.sequence = 2001;
        assert!(metadata
            .validate_policy("arm64", 2000, Some("0.1.0"))
            .is_ok());
    }

    #[test]
    fn test_validate_policy_min_version() {
        let metadata = PackageMetadata::parse_control(CONTROL).unwrap();
        let err = metadata
            .validate_policy("arm64", 2000, Some("0.0.9"))
            .unwrap_err();
        assert!(matches!(err, UpdateError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("requires at least version"));
        assert!(metadata
            .validate_policy("arm64", 2000, Some("0.2.0"))
            .is_ok());
        assert!(metadata.validate_policy("arm64", 2000, None).is_ok());
    }
}
