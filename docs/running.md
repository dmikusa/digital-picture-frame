# Running

For development, use the `Makefile` options listed in [building.md](building.md).

Here's what the make commands are doing:

```bash
# Start the display app first (on the Pi)
./c/photo-frame-display

# Then the manager
./photo-frame-manager /path/to/config.toml

# Or import from a local folder at startup (no USB needed)
./photo-frame-manager --import-dir /path/to/photos /path/to/config.toml
```

## Local admin UI development

To step through the config-mode web UI without the display app, USB watcher, or
remote sync scheduler:

```bash
make dev-ui
# or: cargo run --example dev_admin
```

This starts the admin server on loopback (`127.0.0.1`, first free port in
8100–8199), prints a generated password, and starts with a clean throwaway
config under `target/dev-admin/`. Applying changes saves
`target/dev-admin/config.toml` and stops the server, matching real config mode;
rerun the command to start a fresh session.

## Logs

All application logs are written to `/tmp/photo-frame.log` by the built-in
tmpfs logger. This is an in-memory filesystem — no SD card wear from logging.
The startup line includes the running release version; installs, rollbacks,
and guard actions are recorded in `/var/lib/photo-frame/update/update.log` (see
[updates.md](updates.md#audit-log)).

```bash
tail -f /tmp/photo-frame.log
```

Rotated logs are gzip-compressed at `/tmp/photo-frame.log.1.gz`,
`/tmp/photo-frame.log.2.gz`, etc.

**Note:** systemd stdout/stderr is suppressed (`StandardOutput=null`) for
both services so logging never writes to the SD card; `journalctl` stays empty.
The manager logs to `/tmp/photo-frame.log`, the display app to
`/tmp/photo-frame-display.log` (see below). Both live on tmpfs and are lost on
reboot.

## Config mode fallback

If the display app cannot show the setup QR screen, the manager keeps the admin
server running. The URL, mDNS alternative, username (`photo-frame`), and the
current rotating password are written to `/tmp/photo-frame-setup.txt` (mode
0600) for as long as config mode is active.

```bash
cat /tmp/photo-frame-setup.txt
```

The file is removed when config mode exits: after **Finish**, on USB removal, on
the 10-minute idle timeout, and on shutdown. See
[config.md](config.md#setup-fallback-file).

## Debug/troubleshooting CLI

These commands are for debugging and troubleshooting from an SSH session. They
use the existing `photo-frame-update` binary and do not require a new install
step or update state.

### Toggle config mode

```bash
sudo photo-frame-update config-mode toggle
```

This reads the manager PID from `/tmp/photo-frame.lock` and sends `SIGUSR1`.
From slideshow, importing, or first-sync states the manager enters config mode
(admin server, setup QR screen, fallback credentials file). From config mode or
a pending config-mode retry it leaves without saving staged changes and resumes
the slideshow where appropriate. An empty frame still has nothing else to
display, so it stays in config mode. The request and outcome are logged to
`/tmp/photo-frame.log`.

The caller must be able to signal the manager (root or the service user). A
missing or stale PID lock, or a permission failure, is reported as a clear
error.

### Manage remote sources

```bash
photo-frame-update sources list [--config PATH]
photo-frame-update sources show <name> [--show-secrets] [--config PATH]
photo-frame-update sources add <name> <type> [--param KEY=VALUE]... [--interval SECONDS] [--config PATH]
photo-frame-update sources update <name> [--type TYPE] [--param KEY=VALUE]... [--remove-param KEY]... [--interval SECONDS] [--config PATH]
photo-frame-update sources delete <name> [--keep-photos] [--config PATH]
```

`--config` defaults to `/etc/photo-frame/config.toml`. These commands edit the
config file directly and atomically, preserving unrelated settings (sockets,
resolution, `shutdown_on_hdmi_disconnect_seconds`, etc.) and the existing file
owner/group and mode `0600`. That means running them with `sudo` does not leave
the config root-owned or unreadable by the `photo-frame` service user. They need
no update state and no root when the caller can already read and write the
config file. The manager's remote sync scheduler watches `config.toml`, so
changes are picked up without a restart.

- `list` prints each source's name, type, interval, and last refresh time.
- `show` prints the source details and parameters. Sensitive values are
  redacted as `***` by default; `--show-secrets` prints them. The redaction list
  matches the admin API.
- `add` and `update` reuse the admin UI validation rules (unique non-empty
  names, reserved `usb`, interval > 0, Dropbox/Google Drive/Google Photos
  credential rules). `update` merges `--param` changes into existing params,
  supports removing params with `--remove-param`, and only changes the fields
  you pass.
- `delete` removes the source from `config.toml` and, matching **Finish** in the
  admin UI, deletes that source's locally stored photos and index rows. Use
  `--keep-photos` to leave them. The built-in `usb` source cannot be deleted.

"Last refreshed" is the last attempt time from `<photos_dir>/sync-status.json`,
falling back to `last_sync` when no attempt timestamp exists, formatted in UTC.
If the last attempt failed, the error is shown too; if there is no status yet,
it shows `Never`. The same value is shown on the admin UI Sources and Dashboard
pages.

## Display app log

The display app writes diagnostics to `/tmp/photo-frame-display.log` rather
than stdout/stderr. The service intentionally keeps
`StandardOutput=null`/`StandardError=null` so logging never writes to the SD
card. `/tmp` is a tmpfs, so the log lives in memory and is lost on reboot.

```bash
tail -f /tmp/photo-frame-display.log
```

Lines are UTC and timestamped:

```text
2026-10-21T12:34:56Z INFO Control command: SHOW /tmp/photo-frame-qr.jpg
2026-10-21T12:34:56Z INFO SHOW displayed: /tmp/photo-frame-qr.jpg (fb=42)
```

The file is created with mode 0600 by the `photo-frame` service user and is
flushed after every line; nothing is fsynced. It is capped at 256 KiB: when the
next line would exceed that, the current file is renamed to
`/tmp/photo-frame-display.log.1` (one backup, overwritten on the next rotation)
and a fresh log starts. If the file cannot be opened, the app falls back to
stderr, which systemd discards.

The log covers startup (socket paths, DRM/EGL setup, fade/skip config), socket
lifecycle and pause/resume, every control command (`CLR`/`SHOW`/`RESUME` and
unknown commands), SHOW steps and failures, page-flip errors, fatal `CHECK`/EGL
failures, and shutdown. Normal `IMG` loads are `DEBUG`; load failures and drops
are `WARN`.
