# Config

## Manager config (`config.toml`)

The manager and the root HDMI shutdown service read `config.toml` at startup. All paths are resolved to absolute paths.

```toml
# Required: directory where photos are stored and imported.
# Must exist and be a directory. The manager will canonicalize the path.
# Example: "/var/lib/photo-frame/photos"
photos_dir = "/var/lib/photo-frame/photos"

# Required: Unix socket the display app creates to receive image paths (IMG).
# The manager connects here to send photos to the screen. The display app reads
# the same path from DISPLAY_SOCKET_PATH in display.env, so the two must match.
# The directory should be owned by the service user with mode 0700 so only the
# service can connect (the display service sets RuntimeDirectoryMode=0700).
# Example: "/run/photo-frame/photo-frame.sock"
display_socket_path = "/run/photo-frame/photo-frame.sock"

# Optional: Unix socket the display app creates for control commands
# (CLR/SHOW/RESUME). The manager uses it in config mode to show the setup QR
# screen. The display app reads the same path from CONTROL_SOCKET_PATH in
# display.env, so the two must match.
# Default: "/run/photo-frame/control.sock"
control_socket_path = "/run/photo-frame/control.sock"

# Required: native resolution of the display in "WxH" format.
# Used by the import thread to resize photos via ImageMagick.
# Both width and height must be positive integers.
# Example: "1920x1080"
native_resolution = "1920x1080"

# Optional: how to handle photos with a different aspect ratio than the display.
#   - "fit" (default): resize to fit within the resolution, preserving aspect ratio. May leave black bars.
#   - "fill": resize to fill the resolution, cropping to center. No black bars.
# Acceptable values: "fit", "fill"
aspect_ratio_mode = "fit"

# Optional: number of oldest photos to delete when the disk is full during import.
# Must be greater than 0.
# Default: 20
batch_delete_size = 20

# Optional: maximum size in bytes of a single log file before rotation.
# Logs are written to tmpfs (RAM) to avoid SD card wear.
# Default: 262144 (256 KiB)
log_max_size = 262144

# Optional: number of rotated log files to retain.
# When the current log exceeds log_max_size, it is rotated and older files are purged.
# Default: 2
log_max_files = 2

# Optional: shut down cleanly if the HDMI connector stays disconnected for
# this many seconds. 0 disables it. Only arms after a display has been
# connected once, so booting without HDMI is safe.
# Default: 0
# shutdown_on_hdmi_disconnect_seconds = 30
```

### Config field reference

| Field | Required | Default | Acceptable values |
|-------|----------|---------|-------------------|
| `photos_dir` | Yes | — | Any valid absolute or relative path to an existing directory |
| `display_socket_path` | Yes | — | Any valid absolute or relative path. Legacy alias: `socket_path` |
| `control_socket_path` | No | `"/run/photo-frame/control.sock"` | Any valid absolute or relative path |
| `native_resolution` | Yes | — | `"WxH"` where W and H are positive integers (e.g., `"1920x1080"`) |
| `aspect_ratio_mode` | No | `"fit"` | `"fit"` or `"fill"` |
| `batch_delete_size` | No | `20` | Any positive integer (> 0) |
| `log_max_size` | No | `262144` | Any positive integer (bytes) |
| `log_max_files` | No | `2` | Any positive integer (>= 1) |
| `shutdown_on_hdmi_disconnect_seconds` | No | `0` | Any non-negative integer seconds; `0` disables |

## Remote photo sources

Remote sources are optional. Each `[[remote_sources]]` entry pulls photos from
a cloud folder into the same import pipeline as USB drives.

```toml
# Public Dropbox folder (or any folder the token can read).
# Use either a static access_token or the refresh-token triple shown below,
# never both.
[[remote_sources]]
type = "dropbox"
name = "Family Dropbox"
access_token = "sl.xxxx"
folder = "/Photos"
check_interval_seconds = 86400

# Dropbox with a refresh token. Dropbox access tokens expire after a few hours;
# these three fields let the manager mint a fresh one on demand.
[[remote_sources]]
type = "dropbox"
name = "Family Dropbox (refresh)"
refresh_token = "xxxx"
app_key = "xxxx"
app_secret = "xxxx"
folder = "/Photos"
check_interval_seconds = 86400

# Public Google Drive folder, authenticated with an API key.
[[remote_sources]]
type = "google_drive"
name = "Shared Drive"
folder_id = "1abc123..."
api_key = "AIza..."
check_interval_seconds = 86400

# Private Google Drive folder, read with a service account.
# See docs/google-drive-setup.md. The JSON key can be pasted into the admin UI;
# this example shows the equivalent config file form.
[[remote_sources]]
type = "google_drive"
name = "Private Drive"
folder_id = "1abc123..."
service_account_json = '''{"type":"service_account","client_email":"photo-frame@your-project.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----\n","token_uri":"https://oauth2.googleapis.com/token"}'''
check_interval_seconds = 86400

# Public Google Photos album. Requires only a share link, no sign-in or API key.
# Short links (photos.app.goo.gl/...) and full links (photos.google.com/share/...)
# are accepted. Videos are skipped.
[[remote_sources]]
type = "google_photos"
name = "Family Album"
share_url = "https://photos.app.goo.gl/RRmoy7iwoJUxorei7"
check_interval_seconds = 86400
```

| Field | Required | Description |
|-------|----------|-------------|
| `type` | Yes | `"dropbox"`, `"google_drive"`, `"google_photos"`, or another supported integration |
| `name` | Yes | Unique, non-empty label used in the UI and cursor file |
| `check_interval_seconds` | No | Seconds between sync checks. Default `86400`; must be greater than 0 |
| `access_token` | Dropbox | Static Dropbox API access token. Use this **or** the refresh-token triple, not both |
| `refresh_token`, `app_key`, `app_secret` | Dropbox | Dropbox refresh-token credential set. Exchanged for a short-lived access token that is cached and refreshed 60 seconds before expiry |
| `folder` | No | Dropbox folder to scan. Default: `/Photos` |
| `folder_id` | Google Drive | ID of the shared folder |
| `api_key` | Google Drive | Key for a publicly shared folder |
| `service_account_json` | Google Drive (private) | Full service-account JSON key, as a TOML literal string. See [google-drive-setup.md](google-drive-setup.md) |
| `client_id`, `client_secret`, `refresh_token` | Google Drive (private) | Complete OAuth refresh-token credential set. There is no admin UI flow for creating these; the service-account method is recommended |
| `share_url` | Google Photos | Public album share link. Accepts `photos.app.goo.gl/...` short links or `photos.google.com/share/...` full links. No authentication is used |

A Dropbox source needs exactly one authentication method: a static
`access_token`, or the full `refresh_token` + `app_key` + `app_secret` set.
Supplying both, or only part of the refresh set, is rejected.

A Google Drive source needs `folder_id` and exactly one authentication method:
`api_key`, `service_account_json`, or the full `refresh_token` + `client_id` +
`client_secret` triple. Mixing methods, a partial OAuth triple, or malformed
service-account JSON is rejected.

A Google Photos source needs a public album `share_url`. Google Photos public
albums have no unauthenticated official API, so the manager reads the public
album page and follows pagination through Google's own internal album endpoint.
It skips videos and may need updating if Google changes that page format.
Private albums are not supported; share the album publicly instead.

The admin UI validates these rules when the user clicks **Finish**. An empty
`[[remote_sources]]` list is valid when the frame has photos imported from USB
(the built-in USB source is active). Finishing with no remote sources and no
USB photos is rejected.

### Source tracking and photo removal

Every photo imported after source tracking was added records its source in the
CSV index: `usb` for USB drives (and `--import-dir` local imports), or the
configured remote source name. Existing 3-field index rows remain readable but
have no tracked source.

The built-in **USB** source appears on the Sources page. It is
**Active** when at least one `usb` photo is in the index and **Not setup**
otherwise. The Sources page shows the number of USB photos and, when there are
none, instructions for adding photos from a USB drive. All USB drives share that
one source, and USB is not stored in `config.toml`. The name `usb` is reserved
and cannot be used for a remote source.

Each saved remote source has a **Sync** button on the Sources page. It asks the
remote sync scheduler to run that source immediately instead of waiting for its
`check_interval_seconds`. The same action is available as
`POST /api/sources/<name>/sync` (JSON clients receive `{"ok":true,...}`; browser
form posts redirect back to `/sources`). Pending staged changes for that source
must be applied on the Finish tab first, since the scheduler syncs the saved
configuration. A request for a source that is already syncing runs after the
current sync finishes.

Deleting a remote source in the UI is staged like other changes. When the change
is applied on the **Finish** tab, the frame deletes the local files and index
rows attributed to the removed source and drops their hashes from the dedup set.
Its sync cursor is also removed, so re-adding the source later can import the
photos again. Reverting or leaving config mode without applying keeps all
photos.

For debug/troubleshooting from SSH, `photo-frame-update sources` can list, show,
add, update, or delete remote sources directly in `config.toml`; `delete`
removes the source's local photos by default (`--keep-photos` skips that).
Config writes preserve unrelated settings, the file owner/group, and mode 0600
so a `sudo` edit does not leave the file unreadable by the service user. See
[running.md](running.md#debugtroubleshooting-cli).

> **Prefer a Dropbox refresh token over a static access token.** Dropbox access
> tokens expire after a few hours. A static `access_token` that expires stops
> sync until the config is updated, while a `refresh_token` + `app_key` +
> `app_secret` set lets the manager mint a fresh token automatically.

### Sync cursors

The manager keeps a per-source cursor in `<photos_dir>/sync-cursors.json`. A
value is either a provider cursor (`dbx:<cursor>` for Dropbox,
`gdrive:<pageToken>` for a bearer-auth Google Drive source, or
`gphotos:<id-hashes>` for a Google Photos public album) or a legacy Unix
timestamp in seconds. Dropbox and bearer-auth Drive sources use the provider's
own cursor; Google Photos has no delta endpoint, so it stores compact hashes of
the album's photo IDs and re-lists pages on each sync while only downloading new
IDs. API-key Drive sources keep the timestamp listing, with a 2-second overlap
so a same-second edit is not missed. A legacy numeric Dropbox cursor triggers a
full catch-up listing on the next sync. Cursor entries for removed sources are
dropped when the scheduler reloads the config.

## Config mode

Config mode runs when the frame needs setup. It starts automatically on a fresh
frame (no photos and no remote sources), after a USB drive is imported, or when
a USB drive is inserted during an existing session. For debugging, a running
manager can also be toggled into or out of config mode from an SSH session with
`photo-frame-update config-mode toggle`; leaving via the toggle discards staged
changes without saving. See
[running.md](running.md#debugtroubleshooting-cli).

| Startup condition | Screen |
|-------------------|--------|
| Photos exist | Slideshow (remote sync runs in the background) |
| No photos, remote sources configured | "First remote sync in progress"; switches to the slideshow when photos arrive, or back to config mode if the sync finishes with no photos |
| No photos, no remote sources | Setup QR code and admin URL |

While a USB drive is being imported, the screen shows "Importing photos...".
Inserting a USB drive during config mode stops the old admin server (and its
password/port), imports the drive, then starts a fresh setup session. If the
admin server cannot be created, entry is retried; the manager does not exit. A
display app that cannot show the QR screen never stops the admin server, and the
setup details remain available in `/tmp/photo-frame-setup.txt` (see below).

If there are still no photos when config mode tries to exit (for example after
USB removal or the idle timeout), the frame stays in config mode: there is
nothing else to display. The idle timeout is deferred while the library is
empty and the session stays open. Applying a saved remote-source configuration
with no local photos starts the first-sync screen instead.

The QR code and the primary URL use the frame's detected LAN address
(`http://<ip>:<port>`), so a phone on the same network can connect without any
name-resolution setup. `http://photo-frame.local:<port>` is shown as an optional
alternative. See [deployment.md](deployment.md#optional-mdns-hostname) for the
optional mDNS configuration.

### Setup fallback file

The screen is only one way to get the setup URL and password. While config mode
is active the manager also writes `/tmp/photo-frame-setup.txt` with mode 0600,
owned by the service user. It contains the primary URL, the
`http://photo-frame.local:<port>` alternative, the username (`photo-frame`), and
the password for the current session. An info line is logged with the path when
the file is written.

If the display app cannot show the QR screen (for example because it closed the
control socket), config mode stays active: the admin server keeps running, the
failure is logged, and the manager retries the screen. If the fallback file goes
missing while config mode is active, the next screen retry recreates it. Open the
URL from the fallback file, or copy it off the frame, to finish setup. The file
is removed when config mode exits — after **Finish**, on USB removal, on the idle
timeout, and on shutdown.

The admin session stages changes in memory. Source pages show a toast while
staged changes differ from the saved configuration. The **Finish** tab explains
that those changes are not applied yet, summarizes additions, updates, and
removals, and offers **Apply Changes** or **Revert Changes** (which restores the
saved source list). Applying validates the sources and atomically rewrites
`config.toml`; at least one active source is required: a configured remote
source, or the built-in USB source when the index has `usb` photos. Applying a
source removal also deletes that source's locally stored photos and clears its
dedup hashes. A validation error is reported without stopping the server, and a
write failure leaves the server running so the user can fix the problem and
retry. Leaving config mode with photos present (USB removal or the 10-minute
idle timeout) discards staged changes without writing anything, and Revert
restores the saved sources without deleting photos. With no photos, the frame
stays in config mode rather than resuming an empty slideshow.

Leaving config mode sends `RESUME` to the display app. If that write fails (for
example a broken pipe after the display app closed its control socket), the
manager retries every 2 seconds until the slideshow resumes or it shuts down, so
the QR image is not left on the panel. Starting a new config session cancels the
retry because the display is being paused again.

### Sync status file

The remote sync scheduler writes `<photos_dir>/sync-status.json`:

```json
{"sources":{"Family Dropbox":{"last_sync":123,"last_attempt":123,"state":"ok","error":null}}}
```

`last_sync` is the Unix time of the last successful sync. It is written after
every attempt, reloaded at startup so it survives a manager restart, and used as
the scheduling fallback when the source's cursor is opaque (a `dbx:` or
`gdrive:` provider cursor carries no timestamp of its own). `last_attempt` is
the time of the most recent attempt, whether it succeeded or failed; `state` is
`ok` or `error` and `error` carries the last failure message.

The admin UI Sources and Dashboard pages and the debug CLI's `sources list` and
`sources show` commands display a consistent **Last refreshed** value: the
`last_attempt` time (falling back to `last_sync` when there is no attempt
timestamp), formatted in UTC, with the error appended when the last attempt
failed. Sources with no recorded attempt show `Never`.

The admin API exposes it at `GET /api/status`, together with the staged sources:

```json
{
  "configured_sources": ["Family Dropbox"],
  "count": 1,
  "sources": [{"type": "dropbox", "name": "Family Dropbox", "access_token": "***", "check_interval_seconds": 86400}],
  "usb": {"name": "USB", "active": false, "photo_count": 0},
  "sync": {"sources": {"Family Dropbox": {"last_sync": 123, "last_attempt": 123, "state": "ok", "error": null}}}
}
```

`GET /api/sources` and `GET /api/status` replace sensitive parameter values with
`"***"`: `access_token`, `api_key`, `refresh_token`, `client_id`,
`client_secret`, `app_key`, `app_secret`, and `service_account_json`. Staging,
validation, and the saved `config.toml` keep the real values.

If the status file is missing or unreadable, `sync` is an empty object. The
endpoint requires the config-mode basic-auth password.

## Safe shutdown

Each release package installs the small root service
`photo-frame-hdmi-shutdown.service`, which watches the DRM HDMI connector
status. Setting `shutdown_on_hdmi_disconnect_seconds` in
`/etc/photo-frame/config.toml` (for example `30` seconds) makes it queue
`systemctl poweroff --no-block` after the connector stays disconnected for that
long. The service is root-only so the unprivileged manager needs no sudoers
rule or privileged helper. A frame still on the old `.tar.gz` bundle layout
needs a clean reinstall with the base and release packages once to enable it.

Monitor buttons such as backlight off or volume are internal to the monitor and
do not reach the Pi over HDMI; the backlight-off button keeps HDMI hot-plug
asserted, so it will not trigger the disconnect timeout. See
[hardware.md](hardware.md#safe-shutdown).

## Display app environment variables

The C display app reads these environment variables at startup. The two socket
paths are shared with the manager and must match the corresponding
`config.toml` values; the fade/skip settings are display-only.

| Variable | Default | Description | Acceptable values |
|----------|---------|-------------|-------------------|
| `PHOTO_FRAME_FADE_DURATION` | `1.5` | Fade duration between photos in seconds. `0` = instant cut (no fade). | Any non-negative float (e.g., `0`, `1.5`, `3`) |
| `PHOTO_FRAME_SKIP_FRAMES` | `0` | Skip frames during fade to reduce CPU load. `0` = render every frame, `1` = render every 2nd frame, etc. | Any non-negative integer |
| `PHOTO_FRAME_SCREEN_ASPECT` | unset | Physical panel aspect ratio (`width / height`). Set this when the display scaler accepts a different aspect mode than the panel (for example, a 3:2 panel driven at 1920x1080 needs `1.5`) so photos render at their true shape after scaling. | Positive float less than 100 |
| `DISPLAY_SOCKET_PATH` | `/run/photo-frame/photo-frame.sock` | Socket to listen on for image paths (`IMG`). Must match `display_socket_path`. | Any valid absolute path |
| `CONTROL_SOCKET_PATH` | `/run/photo-frame/control.sock` | Socket to listen on for control commands (`CLR`/`SHOW`/`RESUME`). Must match `control_socket_path`. | Any valid absolute path |

```bash
# Example: 2-second fade, skip every other frame during fade
PHOTO_FRAME_FADE_DURATION=2.0 PHOTO_FRAME_SKIP_FRAMES=1 ./c/photo-frame-display
```
