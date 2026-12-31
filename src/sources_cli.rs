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

//! Debug CLI for inspecting and editing remote sources in `config.toml`.
//!
//! These commands operate directly on the config file (atomically, preserving
//! unrelated settings and file ownership) and do not need the update state
//! directory or root privileges when the caller can read and write the file.
//! The manager's remote sync scheduler watches the config file, so changes are
//! picked up without a restart.

use crate::admin_server::{redact_source, validate_sources_list, SYNC_STATUS_FILE};
use crate::config::{save_config_atomic, Config, RemoteSourceConfig};
use crate::import::remote::{last_refresh_summary_for, SyncStatus};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const EXIT_OK: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;

/// Default manager configuration path.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/photo-frame/config.toml";

/// Default source interval in seconds, matching `RemoteSourceConfig`.
const DEFAULT_INTERVAL_SECONDS: u64 = 86_400;

#[derive(Debug, PartialEq, Eq)]
enum CliError {
    Usage(String),
    Failure(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    List,
    Show,
    Add,
    Update,
    Delete,
}

impl Command {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "list" => Some(Self::List),
            "show" => Some(Self::Show),
            "add" => Some(Self::Add),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Run `photo-frame-update sources ...` and return a process exit code.
pub fn run(args: &[String]) -> i32 {
    run_with_io(args, &mut io::stdout(), &mut io::stderr())
}

pub(crate) fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match execute(args, out) {
        Ok(()) => EXIT_OK,
        Err(CliError::Usage(message)) => {
            let _ = writeln!(err, "error: {}", message);
            let _ = writeln!(
                err,
                "usage: photo-frame-update sources <list|show|add|update|delete> [options]"
            );
            let _ = writeln!(err, "Run 'photo-frame-update sources --help' for details.");
            EXIT_USAGE
        }
        Err(CliError::Failure(message)) => {
            let _ = writeln!(err, "error: {}", message);
            EXIT_FAILURE
        }
    }
}

fn execute(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let Some(first) = args.first() else {
        return Err(CliError::Usage(
            "sources requires a subcommand (list, show, add, update, delete)".to_string(),
        ));
    };
    if first == "-h" || first == "--help" {
        print_help(out);
        return Ok(());
    }
    let command = Command::parse(first).ok_or_else(|| {
        CliError::Usage(format!(
            "unknown sources command '{}' (expected list, show, add, update, or delete)",
            first
        ))
    })?;
    let rest = &args[1..];
    if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_help(out);
        return Ok(());
    }

    match command {
        Command::List => command_list(rest, out),
        Command::Show => command_show(rest, out),
        Command::Add => command_add(rest, out),
        Command::Update => command_update(rest, out),
        Command::Delete => command_delete(rest, out),
    }
}

fn command_list(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let (name, inline) = split_option(arg);
            match name {
                "--config" => {
                    config_path = PathBuf::from(next_value(args, &mut index, name, inline)?);
                }
                other => return Err(CliError::Usage(format!("unknown option '{}'", other))),
            }
        } else {
            return Err(CliError::Usage(format!(
                "list takes no positional arguments (got '{}')",
                arg
            )));
        }
        index += 1;
    }

    let config = load_config(&config_path)?;
    let status = load_status(&config);
    if config.remote_sources.is_empty() {
        let _ = writeln!(out, "No remote sources configured.");
        return Ok(());
    }

    let _ = writeln!(
        out,
        "{:<24} {:<14} {:>10}  LAST REFRESHED",
        "NAME", "TYPE", "INTERVAL"
    );
    for source in &config.remote_sources {
        let last_refresh = last_refresh_summary_for(status.sources.get(&source.name));
        let _ = writeln!(
            out,
            "{:<24} {:<14} {:>10}  {}",
            source.name,
            source.source_type,
            format!("{}s", source.check_interval_seconds),
            last_refresh
        );
    }
    Ok(())
}

fn command_show(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut show_secrets = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let (name, inline) = split_option(arg);
            match name {
                "--config" => {
                    config_path = PathBuf::from(next_value(args, &mut index, name, inline)?);
                }
                "--show-secrets" => {
                    if inline.is_some() {
                        return Err(CliError::Usage(
                            "--show-secrets does not take a value".to_string(),
                        ));
                    }
                    show_secrets = true;
                }
                other => return Err(CliError::Usage(format!("unknown option '{}'", other))),
            }
        } else {
            positional.push(arg.clone());
        }
        index += 1;
    }
    if positional.len() != 1 {
        return Err(CliError::Usage("show requires <name>".to_string()));
    }
    let name = &positional[0];

    let config = load_config(&config_path)?;
    let source = config
        .remote_sources
        .iter()
        .find(|source| source.name == *name)
        .ok_or_else(|| {
            CliError::Failure(format!(
                "source \"{}\" not found in {}",
                name,
                config_path.display()
            ))
        })?;
    let status = load_status(&config);
    let display = if show_secrets {
        source.clone()
    } else {
        redact_source(source)
    };

    let _ = writeln!(out, "Name: {}", display.name);
    let _ = writeln!(out, "Type: {}", display.source_type);
    let _ = writeln!(out, "Interval: {}s", display.check_interval_seconds);
    let _ = writeln!(
        out,
        "Last refreshed: {}",
        last_refresh_summary_for(status.sources.get(&source.name))
    );
    let _ = writeln!(out, "Params:");
    if display.params.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        let mut keys: Vec<&String> = display.params.keys().collect();
        keys.sort();
        for key in keys {
            let _ = writeln!(out, "  {} = {}", key, display.params[key]);
        }
    }
    if !show_secrets {
        let _ = writeln!(
            out,
            "Secrets are redacted; pass --show-secrets to display their real values."
        );
    }
    Ok(())
}

fn command_add(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut interval = DEFAULT_INTERVAL_SECONDS;
    let mut params = HashMap::new();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let (name, inline) = split_option(arg);
            match name {
                "--config" => {
                    config_path = PathBuf::from(next_value(args, &mut index, name, inline)?);
                }
                "--param" => {
                    let raw = next_value(args, &mut index, name, inline)?;
                    let (key, value) = parse_param(&raw)?;
                    params.insert(key, value);
                }
                "--interval" => {
                    let raw = next_value(args, &mut index, name, inline)?;
                    interval = parse_interval(&raw)?;
                }
                other => return Err(CliError::Usage(format!("unknown option '{}'", other))),
            }
        } else {
            positional.push(arg.clone());
        }
        index += 1;
    }
    if positional.len() != 2 {
        return Err(CliError::Usage("add requires <name> <type>".to_string()));
    }
    let name = positional[0].clone();
    let source_type = positional[1].clone();
    if source_type.trim().is_empty() {
        return Err(CliError::Failure(
            "source type must not be empty".to_string(),
        ));
    }

    let mut config = load_config(&config_path)?;
    config.remote_sources.push(RemoteSourceConfig {
        source_type: source_type.clone(),
        name: name.clone(),
        params,
        check_interval_seconds: interval,
    });
    validate_sources_list(&config.remote_sources).map_err(CliError::Failure)?;
    save_config(&config_path, &config)?;
    let _ = writeln!(out, "Added source \"{}\" ({}).", name, source_type);
    Ok(())
}

fn command_update(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut new_type: Option<String> = None;
    let mut set_params = HashMap::new();
    let mut remove_params: Vec<String> = Vec::new();
    let mut interval: Option<u64> = None;
    let mut changed = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let (name, inline) = split_option(arg);
            match name {
                "--config" => {
                    config_path = PathBuf::from(next_value(args, &mut index, name, inline)?);
                }
                "--type" => {
                    new_type = Some(next_value(args, &mut index, name, inline)?);
                    changed = true;
                }
                "--param" => {
                    let raw = next_value(args, &mut index, name, inline)?;
                    let (key, value) = parse_param(&raw)?;
                    set_params.insert(key, value);
                    changed = true;
                }
                "--remove-param" => {
                    let key = next_value(args, &mut index, name, inline)?;
                    if key.trim().is_empty() {
                        return Err(CliError::Usage(
                            "--remove-param requires a non-empty key".to_string(),
                        ));
                    }
                    remove_params.push(key);
                    changed = true;
                }
                "--interval" => {
                    let raw = next_value(args, &mut index, name, inline)?;
                    interval = Some(parse_interval(&raw)?);
                    changed = true;
                }
                other => return Err(CliError::Usage(format!("unknown option '{}'", other))),
            }
        } else {
            positional.push(arg.clone());
        }
        index += 1;
    }
    if positional.len() != 1 {
        return Err(CliError::Usage("update requires <name>".to_string()));
    }
    if !changed {
        return Err(CliError::Usage(
            "update requires at least one of --type, --param, --remove-param, or --interval"
                .to_string(),
        ));
    }
    let name = &positional[0];

    let mut config = load_config(&config_path)?;
    let source = config
        .remote_sources
        .iter_mut()
        .find(|source| source.name == *name)
        .ok_or_else(|| {
            CliError::Failure(format!(
                "source \"{}\" not found in {}",
                name,
                config_path.display()
            ))
        })?;
    if let Some(source_type) = new_type {
        if source_type.trim().is_empty() {
            return Err(CliError::Failure(
                "source type must not be empty".to_string(),
            ));
        }
        source.source_type = source_type;
    }
    // Removals run before sets so `--param` wins if both mention the same key.
    for key in &remove_params {
        source.params.remove(key);
    }
    for (key, value) in set_params {
        source.params.insert(key, value);
    }
    if let Some(seconds) = interval {
        source.check_interval_seconds = seconds;
    }
    validate_sources_list(&config.remote_sources).map_err(CliError::Failure)?;
    save_config(&config_path, &config)?;
    let _ = writeln!(out, "Updated source \"{}\".", name);
    Ok(())
}

fn command_delete(args: &[String], out: &mut dyn Write) -> Result<(), CliError> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut keep_photos = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg.starts_with('-') {
            let (name, inline) = split_option(arg);
            match name {
                "--config" => {
                    config_path = PathBuf::from(next_value(args, &mut index, name, inline)?);
                }
                "--keep-photos" => {
                    if inline.is_some() {
                        return Err(CliError::Usage(
                            "--keep-photos does not take a value".to_string(),
                        ));
                    }
                    keep_photos = true;
                }
                other => return Err(CliError::Usage(format!("unknown option '{}'", other))),
            }
        } else {
            positional.push(arg.clone());
        }
        index += 1;
    }
    if positional.len() != 1 {
        return Err(CliError::Usage("delete requires <name>".to_string()));
    }
    let name = &positional[0];
    if name.eq_ignore_ascii_case(crate::index::USB_SOURCE) {
        return Err(CliError::Failure(
            "the built-in USB source cannot be deleted".to_string(),
        ));
    }

    let mut config = load_config(&config_path)?;
    let Some(position) = config
        .remote_sources
        .iter()
        .position(|source| source.name == *name)
    else {
        return Err(CliError::Failure(format!(
            "source \"{}\" not found in {}",
            name,
            config_path.display()
        )));
    };
    config.remote_sources.remove(position);
    save_config(&config_path, &config)?;

    if keep_photos {
        let _ = writeln!(
            out,
            "Deleted source \"{}\" from {} (kept local photos).",
            name,
            config_path.display()
        );
        return Ok(());
    }

    let photos_dir = resolve_photos_dir(&config.photos_dir);
    let dedup_set = Arc::new(Mutex::new(HashSet::new()));
    match crate::import::remove_source_photos(&photos_dir, name, &dedup_set) {
        Ok(removed) => {
            let _ = writeln!(
                out,
                "Deleted source \"{}\" from {} and removed {} local photo(s).",
                name,
                config_path.display(),
                removed
            );
            Ok(())
        }
        Err(e) => Err(CliError::Failure(format!(
            "deleted source \"{}\" from {}, but failed to delete its local photos: {e}",
            name,
            config_path.display()
        ))),
    }
}

fn print_help(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "photo-frame-update sources — inspect and edit remote sources in config.toml"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Debug/troubleshooting commands (also handy from SSH).");
    let _ = writeln!(
        out,
        "They write the config file atomically, preserve unrelated settings and file"
    );
    let _ = writeln!(
        out,
        "ownership, and need no update state or root when the caller can read/write it."
    );
    let _ = writeln!(
        out,
        "Changes are picked up by the manager without a restart."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Usage: photo-frame-update sources <command> [options]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(out, "  list   [--config PATH]");
    let _ = writeln!(out, "  show   <name> [--show-secrets] [--config PATH]");
    let _ = writeln!(
        out,
        "  add    <name> <type> [--param KEY=VALUE]... [--interval SECONDS] [--config PATH]"
    );
    let _ = writeln!(
        out,
        "  update <name> [--type TYPE] [--param KEY=VALUE]... [--remove-param KEY]... [--interval SECONDS] [--config PATH]"
    );
    let _ = writeln!(out, "  delete <name> [--keep-photos] [--config PATH]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Options:");
    let _ = writeln!(
        out,
        "  --config <path>       Config file (default {})",
        DEFAULT_CONFIG_PATH
    );
    let _ = writeln!(
        out,
        "  --param KEY=VALUE     Add or replace a source parameter (repeatable)"
    );
    let _ = writeln!(
        out,
        "  --remove-param KEY    Remove a source parameter from an existing source"
    );
    let _ = writeln!(
        out,
        "  --interval <seconds>  Check interval in seconds (default {})",
        DEFAULT_INTERVAL_SECONDS
    );
    let _ = writeln!(
        out,
        "  --show-secrets        show: print credentials instead of ***"
    );
    let _ = writeln!(
        out,
        "  --keep-photos         delete: leave locally downloaded photos in place"
    );
    let _ = writeln!(out, "  -h, --help            Show this help");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Secrets are redacted by default in show output. 'Last refreshed' is the"
    );
    let _ = writeln!(
        out,
        "UTC time of the last attempt (falling back to last sync), or Never."
    );
    let _ = writeln!(
        out,
        "delete removes the source's locally stored photos by default, matching Finish."
    );
}

fn load_config(path: &Path) -> Result<Config, CliError> {
    Config::from_file_unmodified(path).map_err(CliError::Failure)
}

fn save_config(path: &Path, config: &Config) -> Result<(), CliError> {
    save_config_atomic(path, config)
        .map_err(|e| CliError::Failure(format!("could not save config {}: {e}", path.display())))
}

fn load_status(config: &Config) -> SyncStatus {
    let photos_dir = resolve_photos_dir(&config.photos_dir);
    SyncStatus::load(&photos_dir.join(SYNC_STATUS_FILE))
}

fn resolve_photos_dir(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    }
}

fn next_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, CliError> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| CliError::Usage(format!("{} requires a value", flag)))
}

fn parse_param(raw: &str) -> Result<(String, String), CliError> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(CliError::Usage(format!(
            "--param expects KEY=VALUE, got '{}'",
            raw
        )));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(CliError::Usage(
            "--param requires a non-empty key".to_string(),
        ));
    }
    if matches!(key, "name" | "type" | "check_interval_seconds") {
        return Err(CliError::Usage(format!(
            "parameter name '{}' is reserved",
            key
        )));
    }
    Ok((key.to_string(), value.to_string()))
}

fn parse_interval(raw: &str) -> Result<u64, CliError> {
    raw.parse::<u64>().map_err(|_| {
        CliError::Usage(format!(
            "--interval requires a non-negative integer, got '{}'",
            raw
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::remote::{SourceStatus, SyncState};
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn run_io(values: &[&str]) -> (i32, String, String) {
        // Tests pass the full `sources ...` command line; `run` receives the
        // arguments after `sources`.
        let values = if values.first() == Some(&"sources") {
            &values[1..]
        } else {
            values
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&args(values), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn write_config(dir: &Path, photos_dir: &Path) -> PathBuf {
        let path = dir.join("config.toml");
        let contents = format!(
            r#"
photos_dir = "{}"
display_socket_path = "/run/photo-frame/photo-frame.sock"
control_socket_path = "/custom/control.sock"
native_resolution = "1024x768"
aspect_ratio_mode = "fill"
batch_delete_size = 7
log_max_size = 1024
log_max_files = 4
shutdown_on_hdmi_disconnect_seconds = 45
"#,
            photos_dir.display()
        );
        fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn write_photo_index(photos_dir: &Path, entries: &[(&str, u64, &str)]) -> Vec<PathBuf> {
        fs::create_dir_all(photos_dir).unwrap();
        let meta = crate::index::IndexMetadata {
            start_line: 0,
            valid_count: 0,
        };
        let mut writer = crate::index::IndexWriter::open(photos_dir, meta).unwrap();
        let mut paths = Vec::new();
        for (seq, (name, hash, source)) in entries.iter().enumerate() {
            let path = photos_dir.join(format!("{seq:05}_{name}"));
            fs::write(&path, b"photo").unwrap();
            writer
                .append(&path.to_string_lossy(), name, *hash, source)
                .unwrap();
            writer.sync_metadata().unwrap();
            paths.push(path);
        }
        paths
    }

    fn read_config(path: &Path) -> Config {
        Config::from_file_unmodified(path).unwrap()
    }

    #[test]
    fn test_help_and_usage_errors() {
        let (code, out, _) = run_io(&["sources", "--help"]);
        assert_eq!(code, EXIT_OK);
        for expected in [
            "list",
            "show",
            "add",
            "update",
            "delete",
            "--show-secrets",
            "--keep-photos",
            "Debug/troubleshooting",
        ] {
            assert!(out.contains(expected), "help missing {expected}: {out}");
        }

        let (code, _, err) = run_io(&["sources"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("requires a subcommand"), "err: {err}");

        let (code, _, err) = run_io(&["sources", "bogus"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("unknown sources command"), "err: {err}");

        let (code, _, err) = run_io(&["sources", "list", "--config"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("--config requires a value"), "err: {err}");

        let (code, _, err) = run_io(&["sources", "add", "--help"]);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty());

        let (code, _, err) = run_io(&["sources", "add", "OnlyName"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("requires <name> <type>"), "err: {err}");
    }

    #[test]
    fn test_add_list_show_redaction_and_preserved_settings() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();

        let (code, out, err) = run_io(&[
            "sources",
            "add",
            "Family Dropbox",
            "dropbox",
            "--param",
            "access_token=sl.secret",
            "--param",
            "folder=/Photos",
            "--interval",
            "3600",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        assert!(
            out.contains("Added source \"Family Dropbox\""),
            "out: {out}"
        );

        let saved = read_config(&config_path);
        assert_eq!(saved.remote_sources.len(), 1);
        let source = &saved.remote_sources[0];
        assert_eq!(source.name, "Family Dropbox");
        assert_eq!(source.source_type, "dropbox");
        assert_eq!(source.check_interval_seconds, 3600);
        assert_eq!(
            source.params.get("access_token"),
            Some(&"sl.secret".to_string())
        );
        assert_eq!(source.params.get("folder"), Some(&"/Photos".to_string()));
        // Unrelated settings must round-trip untouched.
        assert_eq!(saved.shutdown_on_hdmi_disconnect_seconds, 45);
        assert_eq!(
            saved.control_socket_path,
            PathBuf::from("/custom/control.sock")
        );
        assert_eq!(
            saved.display_socket_path,
            PathBuf::from("/run/photo-frame/photo-frame.sock")
        );
        assert_eq!(saved.batch_delete_size, 7);
        assert_eq!(saved.log_max_size, 1024);
        assert_eq!(saved.log_max_files, 4);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (code, out, _) = run_io(&["sources", "list", "--config", &config_arg]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("Family Dropbox"), "list: {out}");
        assert!(out.contains("dropbox"), "list: {out}");
        assert!(out.contains("3600s"), "list: {out}");
        assert!(out.contains("Never"), "list: {out}");

        // show redacts secrets by default.
        let (code, out, _) =
            run_io(&["sources", "show", "Family Dropbox", "--config", &config_arg]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("Family Dropbox"), "show: {out}");
        assert!(out.contains("3600s"), "show: {out}");
        assert!(out.contains("folder = /Photos"), "show: {out}");
        assert!(out.contains("access_token = ***"), "show: {out}");
        assert!(!out.contains("sl.secret"), "secret leaked: {out}");
        assert!(out.contains("Last refreshed: Never"), "show: {out}");

        let (code, out, _) = run_io(&[
            "sources",
            "show",
            "Family Dropbox",
            "--show-secrets",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("access_token = sl.secret"), "show: {out}");
    }

    #[test]
    fn test_add_validation_rejects_bad_sources_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();
        let original = fs::read_to_string(&config_path).unwrap();

        let cases: Vec<Vec<&str>> = vec![
            vec![
                "sources",
                "add",
                "usb",
                "dropbox",
                "--param",
                "access_token=sl.x",
                "--config",
                &config_arg,
            ],
            vec![
                "sources",
                "add",
                "No Token",
                "dropbox",
                "--config",
                &config_arg,
            ],
            vec![
                "sources",
                "add",
                "Zero",
                "dropbox",
                "--param",
                "access_token=sl.x",
                "--interval",
                "0",
                "--config",
                &config_arg,
            ],
            vec![
                "sources",
                "add",
                "Bad Album",
                "google_photos",
                "--param",
                "share_url=https://example.com/nope",
                "--config",
                &config_arg,
            ],
            vec![
                "sources",
                "add",
                "Drive",
                "google_drive",
                "--param",
                "folder_id=f1",
                "--config",
                &config_arg,
            ],
        ];
        for case in cases {
            let (code, _, err) = run_io(&case);
            assert_eq!(code, EXIT_FAILURE, "case {case:?} stderr: {err}");
            assert!(!err.is_empty());
            assert_eq!(
                fs::read_to_string(&config_path).unwrap(),
                original,
                "failed validation must not rewrite config for {case:?}"
            );
        }

        // Reserved parameter names are a usage error and never rewrite the file.
        let (code, _, err) = run_io(&[
            "sources",
            "add",
            "Reserved",
            "immich",
            "--param",
            "name=oops",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("reserved"), "err: {err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

        // Add one valid source, then reject a duplicate name.
        let (code, _, err) = run_io(&[
            "sources",
            "add",
            "Db",
            "dropbox",
            "--param",
            "access_token=sl.x",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        let after_first = fs::read_to_string(&config_path).unwrap();
        let (code, _, err) = run_io(&[
            "sources",
            "add",
            "Db",
            "dropbox",
            "--param",
            "access_token=sl.y",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("more than once"), "err: {err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), after_first);
    }

    #[test]
    fn test_update_merges_params_removes_params_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();

        assert_eq!(
            run_io(&[
                "sources",
                "add",
                "Db",
                "dropbox",
                "--param",
                "access_token=sl.secret",
                "--param",
                "folder=/Old",
                "--param",
                "extra=value",
                "--config",
                &config_arg,
            ])
            .0,
            EXIT_OK
        );

        let (code, out, err) = run_io(&[
            "sources",
            "update",
            "Db",
            "--param",
            "folder=/New",
            "--remove-param",
            "extra",
            "--interval",
            "120",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        assert!(out.contains("Updated source \"Db\""), "out: {out}");

        let saved = read_config(&config_path);
        let source = &saved.remote_sources[0];
        assert_eq!(source.check_interval_seconds, 120);
        assert_eq!(
            source.params.get("access_token"),
            Some(&"sl.secret".to_string()),
            "unspecified params are preserved"
        );
        assert_eq!(source.params.get("folder"), Some(&"/New".to_string()));
        assert!(!source.params.contains_key("extra"));
        assert_eq!(saved.shutdown_on_hdmi_disconnect_seconds, 45);

        // Changing type and replacing provider params works too.
        let (code, _, err) = run_io(&[
            "sources",
            "update",
            "Db",
            "--type",
            "google_photos",
            "--remove-param",
            "access_token",
            "--remove-param",
            "folder",
            "--param",
            "share_url=https://photos.app.goo.gl/RRmoy7iwoJUxorei7",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        let saved = read_config(&config_path);
        let source = &saved.remote_sources[0];
        assert_eq!(source.source_type, "google_photos");
        assert_eq!(
            source.params.get("share_url"),
            Some(&"https://photos.app.goo.gl/RRmoy7iwoJUxorei7".to_string())
        );
        assert!(!source.params.contains_key("access_token"));

        // An update that makes the source invalid is rejected atomically.
        let before = fs::read_to_string(&config_path).unwrap();
        let (code, _, err) = run_io(&[
            "sources",
            "update",
            "Db",
            "--remove-param",
            "share_url",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("share link"), "err: {err}");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), before);

        // Missing source and no-change updates are errors.
        let (code, _, err) = run_io(&[
            "sources",
            "update",
            "Missing",
            "--interval",
            "60",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("not found"), "err: {err}");

        let (code, _, err) = run_io(&["sources", "update", "Db", "--config", &config_arg]);
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("requires at least one"), "err: {err}");
    }

    #[test]
    fn test_last_refresh_in_list_and_show() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        fs::create_dir(&photos_dir).unwrap();
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();

        for name in ["Good", "Bad", "Never"] {
            let (code, _, err) = run_io(&[
                "sources",
                "add",
                name,
                "dropbox",
                "--param",
                "access_token=sl.x",
                "--config",
                &config_arg,
            ]);
            assert_eq!(code, EXIT_OK, "err: {err}");
        }

        let mut status = SyncStatus::default();
        status.sources.insert(
            "Good".to_string(),
            SourceStatus {
                last_sync: Some(1_609_459_100),
                last_attempt: Some(1_609_459_200),
                state: SyncState::Ok,
                error: None,
            },
        );
        status.sources.insert(
            "Bad".to_string(),
            SourceStatus {
                last_sync: None,
                last_attempt: Some(1_609_459_200),
                state: SyncState::Error,
                error: Some("network down".to_string()),
            },
        );
        status.save(&photos_dir.join(SYNC_STATUS_FILE));

        let (code, out, _) = run_io(&["sources", "list", "--config", &config_arg]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("2021-01-01T00:00:00Z"), "list: {out}");
        assert!(
            out.contains("2021-01-01T00:00:00Z (error: network down)"),
            "list: {out}"
        );
        assert!(out.contains("Never"), "list: {out}");

        let (_, out, _) = run_io(&["sources", "show", "Bad", "--config", &config_arg]);
        assert!(
            out.contains("Last refreshed: 2021-01-01T00:00:00Z (error: network down)"),
            "show: {out}"
        );

        // Missing or malformed status still renders as Never.
        fs::write(photos_dir.join(SYNC_STATUS_FILE), "not json").unwrap();
        let (code, out, _) = run_io(&["sources", "list", "--config", &config_arg]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("Never"), "list: {out}");
        assert!(!out.contains("2021-01-01"));
    }

    #[test]
    fn test_delete_removes_config_and_photos_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();
        for name in ["Dropbox", "Keep"] {
            let (code, _, err) = run_io(&[
                "sources",
                "add",
                name,
                "dropbox",
                "--param",
                "access_token=sl.x",
                "--config",
                &config_arg,
            ]);
            assert_eq!(code, EXIT_OK, "err: {err}");
        }
        let paths = write_photo_index(
            &photos_dir,
            &[
                ("usb.jpg", 11, crate::index::USB_SOURCE),
                ("dropbox.jpg", 22, "Dropbox"),
                ("keep.jpg", 33, "Keep"),
            ],
        );

        let (code, out, err) = run_io(&["sources", "delete", "Dropbox", "--config", &config_arg]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        assert!(out.contains("removed 1 local photo"), "out: {out}");

        let saved = read_config(&config_path);
        let names: Vec<_> = saved
            .remote_sources
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, vec!["Keep"]);
        assert_eq!(saved.shutdown_on_hdmi_disconnect_seconds, 45);
        assert!(paths[0].exists(), "USB photo must be kept");
        assert!(!paths[1].exists(), "removed source photo must be deleted");
        assert!(paths[2].exists(), "other source photo must be kept");
        assert_eq!(
            crate::index::count_photos_by_source(&photos_dir, "Dropbox").unwrap(),
            0
        );
        assert_eq!(
            crate::index::count_photos_by_source(&photos_dir, "Keep").unwrap(),
            1
        );
    }

    #[test]
    fn test_delete_keep_photos_and_reject_usb_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let photos_dir = dir.path().join("photos");
        let config_path = write_config(dir.path(), &photos_dir);
        let config_arg = config_path.to_string_lossy().to_string();
        let (code, _, err) = run_io(&[
            "sources",
            "add",
            "Dropbox",
            "dropbox",
            "--param",
            "access_token=sl.x",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        let paths = write_photo_index(&photos_dir, &[("dropbox.jpg", 22, "Dropbox")]);

        let (code, out, err) = run_io(&[
            "sources",
            "delete",
            "Dropbox",
            "--keep-photos",
            "--config",
            &config_arg,
        ]);
        assert_eq!(code, EXIT_OK, "err: {err}");
        assert!(out.contains("kept local photos"), "out: {out}");
        assert!(read_config(&config_path).remote_sources.is_empty());
        assert!(paths[0].exists(), "--keep-photos must leave files alone");
        assert_eq!(
            crate::index::count_photos_by_source(&photos_dir, "Dropbox").unwrap(),
            1
        );

        let (code, _, err) = run_io(&["sources", "delete", "usb", "--config", &config_arg]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("USB source cannot be deleted"), "err: {err}");

        let (code, _, err) = run_io(&["sources", "delete", "Missing", "--config", &config_arg]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("not found"), "err: {err}");
    }

    #[test]
    fn test_missing_config_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let path_arg = path.to_string_lossy().to_string();
        let (code, _, err) = run_io(&["sources", "list", "--config", &path_arg]);
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("Failed to read config file"), "err: {err}");
    }
}
