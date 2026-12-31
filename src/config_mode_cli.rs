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

//! Debug CLI for toggling config mode on the running manager.
//!
//! The CLI locates the manager through its PID lock file and sends `SIGUSR1`.
//! The manager's signal loop only sets an atomic flag; the config-mode thread
//! consumes it and performs the state transition. This is a troubleshooting
//! tool for entering or leaving setup from an SSH session without a USB drive.

use crate::config_mode::MANAGER_PID_LOCK_PATH;
use std::io::{self, Write};
use std::path::Path;

const EXIT_OK: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;

/// Run `photo-frame-update config-mode ...` and return a process exit code.
pub fn run(args: &[String]) -> i32 {
    run_with_io(args, &mut io::stdout(), &mut io::stderr())
}

pub(crate) fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_help(out);
        return EXIT_OK;
    }

    let Some(command) = args.first() else {
        let _ = writeln!(err, "error: config-mode requires 'toggle'");
        let _ = writeln!(err, "usage: photo-frame-update config-mode toggle");
        return EXIT_USAGE;
    };
    if command != "toggle" {
        let _ = writeln!(err, "error: unknown config-mode command '{}'", command);
        let _ = writeln!(err, "usage: photo-frame-update config-mode toggle");
        return EXIT_USAGE;
    }
    if args.len() > 1 {
        let _ = writeln!(err, "error: unexpected argument '{}'", args[1]);
        let _ = writeln!(err, "usage: photo-frame-update config-mode toggle");
        return EXIT_USAGE;
    }

    match toggle_manager(Path::new(MANAGER_PID_LOCK_PATH), &send_sigusr1) {
        Ok(pid) => {
            let _ = writeln!(
                out,
                "Sent config-mode toggle request to photo-frame-manager (PID {}).",
                pid
            );
            let _ = writeln!(out, "The outcome is logged in /tmp/photo-frame.log.");
            EXIT_OK
        }
        Err(message) => {
            let _ = writeln!(err, "error: {}", message);
            EXIT_FAILURE
        }
    }
}

fn print_help(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "photo-frame-update config-mode — toggle config mode on the running manager"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Usage: photo-frame-update config-mode toggle");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Debug/troubleshooting command for use from an SSH session:"
    );
    let _ = writeln!(
        out,
        "  toggle   Enter config mode from slideshow/first-sync, or leave"
    );
    let _ = writeln!(out, "           config mode without saving staged changes.");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Sends SIGUSR1 to the PID recorded in {}.",
        MANAGER_PID_LOCK_PATH
    );
    let _ = writeln!(
        out,
        "Requires permission to signal the manager (root or the service user)."
    );
}

/// Read the PID lock, verify the process is alive, and deliver a toggle signal.
fn toggle_manager(
    lock_path: &Path,
    send: &dyn Fn(i32) -> Result<(), String>,
) -> Result<i32, String> {
    let pid = read_manager_pid(lock_path)?;
    send(pid)?;
    Ok(pid)
}

fn read_manager_pid(lock_path: &Path) -> Result<i32, String> {
    let contents = match std::fs::read_to_string(lock_path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "photo-frame-manager is not running (no PID lock at {})",
                lock_path.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "could not read PID lock {}: {e}",
                lock_path.display()
            ));
        }
    };

    let pid: i32 = contents.trim().parse().map_err(|_| {
        format!(
            "invalid PID '{}' in {}",
            contents.trim(),
            lock_path.display()
        )
    })?;
    if pid <= 0 {
        return Err(format!("invalid PID {} in {}", pid, lock_path.display()));
    }

    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Err(format!(
                "photo-frame-manager is not running (stale PID lock for PID {})",
                pid
            )),
            // The process exists but we lack permission to probe it. Let the
            // signal send report the permission error with a useful hint.
            Some(libc::EPERM) => Ok(pid),
            _ => Err(format!(
                "could not check photo-frame-manager PID {}: {error}",
                pid
            )),
        };
    }
    Ok(pid)
}

fn send_sigusr1(pid: i32) -> Result<(), String> {
    let rc = unsafe { libc::kill(pid, libc::SIGUSR1) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Err(format!("photo-frame-manager (PID {}) is not running", pid)),
        Some(libc::EPERM) => Err(format!(
            "not permitted to signal photo-frame-manager (PID {}); run as root or the service user",
            pid
        )),
        _ => Err(format!(
            "failed to send toggle signal to photo-frame-manager (PID {}): {error}",
            pid
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn run_io(args: &[String]) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn test_help_is_ok() {
        let (code, out, err) = run_io(&args(&["--help"]));
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("config-mode toggle"), "help: {out}");
        assert!(out.contains("Debug/troubleshooting"), "help: {out}");
        assert!(err.is_empty());
    }

    #[test]
    fn test_requires_toggle_subcommand() {
        let (code, _, err) = run_io(&args(&[]));
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("requires 'toggle'"), "err: {err}");

        let (code, _, err) = run_io(&args(&["bogus"]));
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("unknown config-mode command"), "err: {err}");

        let (code, _, err) = run_io(&args(&["toggle", "extra"]));
        assert_eq!(code, EXIT_USAGE);
        assert!(err.contains("unexpected argument"), "err: {err}");
    }

    #[test]
    fn test_missing_lock_reports_manager_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("photo-frame.lock");
        let called = std::cell::Cell::new(false);
        let result = toggle_manager(&lock, &|_pid| {
            called.set(true);
            Ok(())
        });
        let err = result.unwrap_err();
        assert!(err.contains("not running"), "err: {err}");
        assert!(!called.get());
    }

    #[test]
    fn test_invalid_lock_pid_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("photo-frame.lock");
        std::fs::write(&lock, "not-a-pid\n").unwrap();
        let err = toggle_manager(&lock, &|_| Ok(())).unwrap_err();
        assert!(err.contains("invalid PID"), "err: {err}");

        std::fs::write(&lock, "0\n").unwrap();
        let err = toggle_manager(&lock, &|_| Ok(())).unwrap_err();
        assert!(err.contains("invalid PID"), "err: {err}");
    }

    #[test]
    fn test_stale_lock_pid_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("photo-frame.lock");
        std::fs::write(&lock, format!("{}\n", i32::MAX)).unwrap();
        let err = toggle_manager(&lock, &|_| Ok(())).unwrap_err();
        assert!(err.contains("stale PID lock"), "err: {err}");
    }

    #[test]
    fn test_live_lock_delivers_pid_and_propagates_send_error() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("photo-frame.lock");
        let pid = std::process::id() as i32;
        std::fs::write(&lock, format!("{pid}\n")).unwrap();

        let seen = std::cell::Cell::new(0);
        let delivered = toggle_manager(&lock, &|signaled| {
            seen.set(signaled);
            Ok(())
        })
        .unwrap();
        assert_eq!(delivered, pid);
        assert_eq!(seen.get(), pid);

        let err = toggle_manager(&lock, &|_| Err("permission denied".to_string())).unwrap_err();
        assert!(err.contains("permission denied"), "err: {err}");
    }

    #[test]
    fn test_toggle_run_reports_not_running() {
        // The real lock path likely does not exist in the test environment;
        // this exercises the clear CLI error path without signaling anything.
        if Path::new(MANAGER_PID_LOCK_PATH).exists() {
            return;
        }
        let (code, _, err) = run_io(&args(&["toggle"]));
        assert_eq!(code, EXIT_FAILURE);
        assert!(err.contains("not running"), "err: {err}");
    }
}
