# Updates

This document describes the update tool that is in the tree today:
`photo-frame-update`, the signed release packages it installs, the state it
keeps, and the manual CI workflow that signs a release. It covers the app-only
update path: `photo-frame-manager`, `photo-frame-display`, the updater itself,
and the systemd unit files shipped in each release. The operating system,
kernel, firmware, and bootloader are not part of a release package; they follow
the apt policy in [OS security updates](#10-os-security-updates-and-kernel-cadence).

The base `photo-frame-manager` package installs shared files, the user, and the
directories. Each release is a separate Debian package with a unique package
name (`photo-frame-release-<sanitized-version>`) that installs only under
`/opt/photo-frame/releases/<version>/`. `photo-frame-update` verifies the
release package's checksum and signature, installs the new package alongside
the old ones, flips the `current` symlink, and rolls back on a failed health
check. There are no A/B partitions, no RAUC or SWUpdate, and no `dietpi-backup`.

There is no migration from the old `.tar.gz` update bundle format. A frame
installed from an old bundle layout should be cleaned and reinstalled with the
base and release `.deb` packages.

## 1. Overview and trust model

A release is three files: a `.deb` package, a checksum file, and a signature
file. The `.deb` carries the three binaries, the four systemd units, and Debian
control metadata (including the release sequence). The checksum file holds the
SHA-256 of the `.deb`. The signature file holds an Ed25519 signature over the
exact bytes of the checksum file.

The device trusts a fixed list of Ed25519 public keys compiled into
`photo-frame-update` from `packaging/update-keys/*.pub`. Each key has a short ID
taken from its filename, such as `2026-10`. The signature contains the signing
public key; the updater matches it against the compiled list, verifies the
signature, and refuses the package if the key is unknown.

The compiled list starts empty on purpose. A build with no pinned key refuses
every install. Adding a key and rebuilding the tool is a required provisioning
step; it is covered in section 5.

There is no certificate, no certificate authority, no expiry date, no revocation
list, and no network lookup during verification. A signature that was valid in
2026 is still valid in 2036. Everything needed to check a release is either in
the package or in the updater binary.

The trust anchor is software only. The Pi Zero 2 W has no secure boot, so
somebody with the SD card can replace `photo-frame-update` and its compiled key
list as easily as they can replace the manager. Signing removes the "malicious
network or mirror" and "wrong file" risks. It does not remove the physical-access
risk.

```
local file or HTTPS ──> photo-frame-release-*.deb ──> .deb.sha256 ──> Ed25519 .deb.sha256.sig
                                  │                        │                       │
                                  └────────────────────────┴───────────────────────┘
                                                           │
                                             photo-frame-update (compiled keys)
                                                           │
                            verify, inspect metadata, apt install, flip, health check
```

## 2. Packages and release layout

### Base package: `photo-frame-manager`

The base package is built by `cargo-deb` and owns only shared, non-versioned
files:

- the `photo-frame` user and group and the `/opt/photo-frame`, `releases/`,
  and `.staging/` directories,
- `/etc/photo-frame/config.toml` and `/etc/photo-frame/display.env` (both
  conffiles),
- `/var/lib/photo-frame/photos`, `/etc/photo-frame`, and the root-only
  `/var/lib/photo-frame/update` state directory,
- the tiny `/usr/bin/photo-frame-update` wrapper script, which execs
  `/opt/photo-frame/current/bin/photo-frame-update "$@"`.

It does not contain release binaries, systemd unit files, or a seeded release.
Its postinst creates the user, group, directories, and ownership only. Its
prerm stops services on removal but does nothing on upgrade.

### Release package: `photo-frame-release-<sanitized-version>`

`scripts/build-release-deb.sh` writes two files, for example:

```
photo-frame-release-0.2.0-arm64.deb
photo-frame-release-0.2.0-arm64.deb.sha256
```

Signing adds the third:

```
photo-frame-release-0.2.0-arm64.deb.sha256.sig
```

The package name is unique per release:
`photo-frame-release-<sanitized-version>`. Sanitizing lowercases the version,
maps anything outside `[a-z0-9.+-]` to `-`, and prefixes `v` if the result does
not start with a letter or digit. For example version `0.2.0-RC1` becomes
`photo-frame-release-0.2.0-rc1`. The package `Version` field is the full
release version.

Because the package name changes for every release, installing a new release
package does not upgrade or remove the previous release package. Both stay
installed side by side until `gc` purges the old one. This is what makes
rollback an instant symlink flip instead of a reinstall.

The installed payload is:

```
/opt/photo-frame/releases/<version>/bin/photo-frame-manager
/opt/photo-frame/releases/<version>/bin/photo-frame-display
/opt/photo-frame/releases/<version>/bin/photo-frame-update
/opt/photo-frame/releases/<version>/systemd/photo-frame-display.service
/opt/photo-frame/releases/<version>/systemd/photo-frame-manager.service
/opt/photo-frame/releases/<version>/systemd/photo-frame-hdmi-shutdown.service
/opt/photo-frame/releases/<version>/systemd/photo-frame-update-guard.service
```

Binaries are mode `0755`; units are mode `0644`.

Control metadata:

| Field | Meaning |
|-------|---------|
| `Package` | `photo-frame-release-<sanitized-version>`, checked against `Version`. |
| `Version` | Full release version and release directory name. |
| `Architecture` | Canonical Debian architecture (`arm64` or `amd64`). |
| `Depends` | `photo-frame-manager, imagemagick, libdrm2, libegl1, libgbm1`. |
| `X-Photo-Frame-Sequence` | Required monotonic anti-rollback sequence. |
| `X-Photo-Frame-Min-Version` | Optional oldest installed version the package supports. |

The generated `postinst` is inert when `/opt/photo-frame/current` already
resolves to a directory. On a fresh install with no `current`, it invokes the
release's own updater:

```sh
/opt/photo-frame/releases/<version>/bin/photo-frame-update adopt <version> <sequence>
```

That hidden internal `adopt` command creates `current`, reconciles the unit
symlinks and enablement links, runs `systemctl daemon-reload`, starts the app
services, and records the initial state at the package's sequence. Normal
updates never run service activation from a maintainer script; the updater owns
activation and restarts. Release packages have no `prerm`.

The version is also the release directory name, so it must match
`[A-Za-z0-9._+-]+`, must not start with a dot, and is capped at 64 characters.

### Systemd unit symlinks

Each release ships its own unit files. The stable links in
`/etc/systemd/system/` point through `current`:

```
/etc/systemd/system/photo-frame-display.service
    -> /opt/photo-frame/current/systemd/photo-frame-display.service
/etc/systemd/system/photo-frame-manager.service
    -> /opt/photo-frame/current/systemd/photo-frame-manager.service
/etc/systemd/system/photo-frame-hdmi-shutdown.service
    -> /opt/photo-frame/current/systemd/photo-frame-hdmi-shutdown.service
/etc/systemd/system/photo-frame-update-guard.service
    -> /opt/photo-frame/current/systemd/photo-frame-update-guard.service
```

Enablement links live in `/etc/systemd/system/multi-user.target.wants/` and
point at the stable links in `/etc/systemd/system/`. Flipping `current`
therefore switches both binaries and unit definitions atomically. The updater
reconciles the links after every activation and rollback: it creates or updates
links for every `photo-frame-*.service` in the target release, removes stale
managed links for units no longer present, and reloads systemd.

### Sidecars and metadata

The `.deb.sha256` file is standard `sha256sum` output. Note the two spaces
between the digest and the file name:

```
9c1f0b6d…  photo-frame-release-0.2.0-arm64.deb
```

The updater accepts exactly one non-empty line, requires the filename column,
and uses the sidecar digest for the `.deb`; it ignores the recorded filename
when locating the file.

The `.deb.sha256.sig` file is a standard armored OpenSSH signature:

```text
-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg...
-----END SSH SIGNATURE-----
```

It is produced by `ssh-keygen -Y sign -n photo-frame-update` and signs the exact
bytes of the `.deb.sha256` file, not the `.deb`. The SSHSIG contains the signing
public key; the updater requires that key to exactly match one in
`packaging/update-keys/` and derives the key ID from that file. The chain is
deliberate: the signature authenticates the checksum, and the checksum
authenticates the package.

The updater copies or downloads the `.deb` into root-only staging and verifies
that copy before running `dpkg-deb -f` to inspect metadata. Hard caps:

| Limit | Value |
|-------|-------|
| Package size | 100 MiB |
| Signature file | 64 KiB |
| Checksum sidecar | 8 KiB |

Nothing is installed or activated until the signature, sidecar digest,
caller-supplied digest (when present), package name, version, architecture,
sequence floor, and minimum version all pass.

## 3. Commands

```
photo-frame-update install <path|https-url> [--sha256 <hex>]
photo-frame-update rollback
photo-frame-update list
photo-frame-update status
photo-frame-update gc
photo-frame-update guard [--grace-seconds N]
photo-frame-update keys
photo-frame-update config-mode toggle
photo-frame-update sources <list|show|add|update|delete> [options]
```

The internal `adopt <version> <sequence>` command exists for the release package
postinst; it is not shown in help and is not part of the normal operator flow.

`keys` only reads the compiled key list, and `sources` reads/writes the config
file directly (no root needed when the caller can read and write it).
`config-mode toggle` signals the running manager, so run it as root or the
service user. The other update commands read root-only state under
`/var/lib/photo-frame/update` or change the install, so run them with `sudo`.
`config-mode` and `sources` are debug/troubleshooting tools; see
[running.md](running.md#debugtroubleshooting-cli).

Exit codes are `0` on success, `1` on an install or verification failure, and `2`
on a usage error.

### Local install

Copy all three files into one directory. The sidecars must sit next to the
`.deb`; the updater does not look anywhere else.

```bash
sudo photo-frame-update install \
  /media/usb0/photo-frame-release-0.2.0-arm64.deb
```

`--sha256` is optional for a local file. When supplied, the copied package must
match it as well as the `.deb.sha256` sidecar. Verification runs against the copy
in staging, so the file cannot be swapped between hashing and installation.

### HTTPS install

```bash
sudo photo-frame-update install \
  https://github.com/dmikusa/photo-frame/releases/download/v0.2.0/photo-frame-release-0.2.0-arm64.deb \
  --sha256 9c1f0b6d…
```

`--sha256` is required for a URL. The updater fetches the checksum and signature
from the same URL with `.sha256` and `.sha256.sig` appended, verifies the
signature, downloads the `.deb`, and checks it against both the sidecar and the
digest you passed. The out-of-band digest catches "this is a validly signed
release, but not the one I meant to install".

Only `https://` URLs are accepted. A redirect to anything other than HTTPS is
refused, and more than five redirects is an error. Connect timeout is 30 seconds
and the whole request times out at 120 seconds.

### Inspecting and managing releases

```bash
$ sudo photo-frame-update list
VERSION                SIZE  STATE
0.2.0               12.3 MiB  current
0.1.0               12.1 MiB  previous
0.1.0-rc1           12.0 MiB
```

`list` shows resident release directories, newest first, with a recursive size
and the `current`/`previous` flags from state.

```bash
$ sudo photo-frame-update status
current:    0.2.0
previous:   0.1.0
last_good:  0.2.0
pending:    none
sequence:   7
releases:   3
audit log:  /var/lib/photo-frame/update/update.log
current link: /opt/photo-frame/current -> releases/0.2.0
```

`sequence` is the anti-rollback floor, not the sequence of the active release, so
it can be higher than the current version after a rollback. If the symlink points
at a missing directory, `status` marks it `(MISSING)`.

```bash
$ sudo photo-frame-update gc
removed: 0.0.9
kept:    3 releases
```

`gc` keeps `current`, `previous`, `last_good`, pending releases, and the four
most recently modified release directories, so at most six are normally kept.
It purges installed `photo-frame-release-*` packages that are not in that keep
set (including orphaned release packages) and removes unreferenced release
directories. It runs automatically after a successful install. A `gc` failure is
a warning, not an install failure. Failed installs purge their own package and
remove their release directory, and retrying `install` cleans up any
unreferenced leftover.

```bash
$ sudo photo-frame-update rollback
rolled back from 0.2.0 to 0.1.0
```

`rollback` takes no arguments. It verifies the recorded `previous` release
directory and package are still installed, activates it, reconciles the unit
symlinks, reloads systemd, restarts services, and runs the same health check as
an install. It swaps `current` and `previous` on success and leaves the sequence
floor alone. It refuses when no previous release is recorded, when the directory
or package is missing, or when the previous release is already current. On a
failed health check it restores the previously active release.

```bash
$ sudo photo-frame-update guard
no pending update
```

`guard` is the boot-guard entry point. It reports `no pending update`, confirms
an active pending release, rolls back an unhealthy one (reconciling units,
reloading systemd, and restarting services), or clears a pending marker whose
release never became active. A cleared pending package is left for `gc`.
`--grace-seconds N` sleeps before the health check; the systemd unit passes 30.
The default is 0.

```bash
$ photo-frame-update keys
2026-10
```

`keys` prints one key ID per line. It does not print fingerprints. If the build
has no trusted keys, it prints a warning to stderr and exits 0:

```
warning: no trusted update keys are baked into this build; all installs will be refused
```

### Development flags

`--root`, `--state-dir`, `--log`, `--systemd-dir`, and `--no-restart` exist for
tests. They let a developer point the tool at a temporary root, state directory,
and systemd unit directory, and skip systemctl and the health check. They are
not part of the supported production flow and are not covered by the install
procedure.

## 4. Install, activation, health check, rollback, guard

An install never overwrites a running binary. It verifies the package, installs
a new uniquely named package alongside the old ones, then flips one symlink and
reconciles the unit links.

1. Load `/var/lib/photo-frame/update/state.json`. A missing file is an empty
   state; a corrupt one aborts the install.
2. Verify the SSH signature over the `.deb.sha256` bytes. The embedded public key
   must match a pinned key; an empty compiled key list, an untrusted key, or a
   bad signature ends the install here.
3. Copy (local) or download (HTTPS) the `.deb` into
   `/opt/photo-frame/.staging` (mode 0700), then hash that copy.
4. Compare the hash with the sidecar and, when supplied, with `--sha256`.
5. Inspect control metadata with `dpkg-deb -f` and validate it:
   - the package name has the `photo-frame-release-` prefix and matches
     `photo-frame-release-<sanitized version>`,
   - the version is safe,
   - the architecture is canonical and matches the host (`arm64` or `amd64`),
   - `X-Photo-Frame-Sequence` is present and not below the stored floor,
   - `X-Photo-Frame-Min-Version`, when present, is not newer than `current`.
6. Refuse if the release directory or package name is referenced by `current`,
   `previous`, `last_good`, or pending state. An unreferenced package or release
   directory left over from a failed attempt is purged/removed so the same
   package can be retried.
7. Install the `.deb` with `apt-get install -y <absolute-path>` and
   `DEBIAN_FRONTEND=noninteractive`, falling back to `dpkg -i` when needed.
   Because the package name is unique, old release packages stay installed. The
   package `postinst` is inert because `current` already exists.
8. Verify the release directory has the three binaries and four units.
9. Write the pending marker into `state.json` with `from`, `to`, `sequence`,
   `key_id`, `source`, and `started_at`.
10. Create a temporary symlink and rename it over `/opt/photo-frame/current`.
    That rename is the activation point, and it switches binaries and units
    together.
11. Reconcile `/etc/systemd/system/photo-frame-*.service` and the
    `multi-user.target.wants` links for the new release, then run
    `systemctl daemon-reload`.
12. Restart `photo-frame-display.service`, `photo-frame-manager.service`, and
    `photo-frame-hdmi-shutdown.service`. The update guard is not restarted or
    run during an update; it is enabled for the next boot.
13. Run the health check for up to 30 seconds.
14. On success, set `current` to the new version, record the old version as
    `previous` (when different), set `last_good`, raise the sequence floor,
    clear `pending`, append to the audit log, and run GC.
15. On failure, activate the recorded previous release if it still exists,
    reconcile its unit links, reload systemd, restart services, clear `pending`,
    purge the failed package, remove its release directory, record the revert,
    and return an error. If there is no usable previous release, remove the
    `current` symlink, clear the managed unit links, clear `pending`, purge the
    failed package, remove its release directory, record the failure, and return
    an error.

If package installation itself fails, the updater purges the partially installed
package if present, removes any partial release directory, records the failure,
and leaves `current` and state untouched.

The health check probes every 500 ms and requires exactly two things:

| Check | Pass condition |
|-------|----------------|
| Services | `systemctl is-active --quiet` succeeds for `photo-frame-display.service` and `photo-frame-manager.service` |
| Sockets | `/run/photo-frame/photo-frame.sock` and `/run/photo-frame/control.sock` exist and are sockets |

`photo-frame-hdmi-shutdown.service` is restarted and enabled, but is not required
to be active: it exits cleanly when
`shutdown_on_hdmi_disconnect_seconds` is `0`. There is no `healthy` file, no
restart-count check, and no photos-directory check. The socket paths are
hardcoded, so moving the sockets in `config.toml` and `display.env` makes a
post-update health check fail.

### Fresh install adoption

`/usr/bin/photo-frame-update` is only a wrapper for
`/opt/photo-frame/current/bin/photo-frame-update`, so it cannot work before a
release exists. On a fresh install, the release package's `postinst` sees no
`current` and invokes its own updater with the internal `adopt <version>
<sequence>` command. `adopt` validates the release layout, flips `current`,
reconciles units, runs `systemctl daemon-reload`, starts the app services, and
writes state with `current` and `last_good` set to the release, `previous` and
`pending` null, and `sequence` set to the package sequence. It does not run a
health check. Once `current` exists, later package postinst runs are inert and
`photo-frame-update` owns every change.

### Boot guard

`photo-frame-update-guard.service` is a oneshot unit that runs **after** both app
units on every boot:

```ini
After=photo-frame-manager.service photo-frame-display.service
Wants=photo-frame-manager.service photo-frame-display.service
ExecStart=/opt/photo-frame/current/bin/photo-frame-update guard --grace-seconds 30
```

It is enabled by the release package and is a no-op when `pending` is null. When
an active pending install exists it waits 30 seconds, runs the health check, and
then either confirms the release (reconciling unit links, reloading systemd, and
updating `current`, `previous`, `last_good`, and `sequence`) or reverts to
`pending.from`, reconciles unit links, reloads systemd, restarts the services,
and records the rollback.

Activation is detected from two sources. The guard treats the pending release as
active if either the `current` symlink or `state.current` names `pending.to`. The
symlink is what the services actually run, and `state.current` covers the window
where state was updated first. If neither names the pending release, the guard
assumes the install never activated, clears `pending`, and records `cleared`; the
unreferenced package is left for `gc`.

Because the unit runs after the app services, it cannot stop a broken release
from starting. It detects the failure during the grace period plus health check
and rolls back. There is no attempt counter and no `guard --clear`; the guard
confirms, reverts, or clears a marker for a release that never activated.

### Rollback

`rollback` is the manual path. It requires a recorded `previous` release whose
directory and package are still installed, and writes a pending marker before
flipping, so a power loss mid-rollback is handled by the guard the same way as an
install. It reconciles unit links and reloads systemd after the flip. On success
it swaps `current` and `previous` and leaves `last_good` on the now-active
release. The sequence floor does not change, so rolling back does not authorize
an older package later. If the rollback target fails its health check, the
previously active release is restored.

### GC and package retention

Release packages and directories are kept for `current`, `previous`, `last_good`,
any pending release, and the four most recently modified release directories.
`gc` purges every other installed `photo-frame-release-*` package (including
orphans with no release directory) with `apt-get purge -y`, falling back to
`dpkg --purge`, and removes any remaining release directories. It never touches
the base `photo-frame-manager` package or other system packages.

## 5. Generating a signing key and pinning it

Keys are Ed25519 OpenSSH keys. Generate one in Bitwarden (or with
`ssh-keygen -t ed25519`), then copy the public-key line into a file named by its
key ID:

```bash
# Public key from Bitwarden or `cat update-signing-2026-10.pub`
ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA... 2026-10
```

Save that line as:

```text
packaging/update-keys/2026-10.pub
```

The filename without `.pub` is the key ID. `build.rs` parses every `*.pub` file
in that directory and compiles the raw 32-byte keys into `photo-frame-update`;
there is no hex array to edit and no runtime key-file lookup. Commit only the
`.pub` file. Multiple `.pub` files mean multiple trusted IDs.

The private key stays in Bitwarden and is copied into the
`release-signing` environment as `UPDATE_SIGNING_KEY`. It must be an OpenSSH
private key and must be usable without an interactive passphrase in CI. Never
commit it or copy it to the frame. Back it up: a lost key cannot sign anything
the device will accept; recovery means a second trusted key or a reflash.

Rebuild `photo-frame-update` and include the rebuilt binary in the release
package. The trusted set lives in the binary, so adding a key is a file addition
plus a rebuild, not an installed key file. There is no public-key file installed
by apt and no key directory used at runtime.

The fingerprint to compare against the signing environment is:

```bash
ssh-keygen -lf packaging/update-keys/2026-10.pub
```

`photo-frame-update keys` does not print fingerprints; compare IDs only there,
and keep the fingerprint check on the signing machine.

Build an unsigned release package:

```bash
make release-deb VERSION=0.2.0 SEQUENCE=2000
```

That runs `scripts/build-release-deb.sh` and writes
`dist/release/photo-frame-release-0.2.0-arm64.deb` plus its `.deb.sha256`. Pass
`MIN_VERSION=0.1.0` to set `X-Photo-Frame-Min-Version`; CI derives the sequence
from the semver parts.

Sign the checksum:

```bash
UPDATE_SIGNING_KEY="$(cat update-signing-2026-10)" \
  scripts/sign-checksum.sh \
    dist/release/photo-frame-release-0.2.0-arm64.deb.sha256
```

The script reads the OpenSSH private key from the environment only, runs
`ssh-keygen -Y sign -n photo-frame-update`, requires the key to be usable
without an interactive passphrase, and writes the armored SSH signature with
mode 0600. The output is
`photo-frame-release-0.2.0-arm64.deb.sha256.sig`.

Test the exact CI path locally before storing the key. This fails immediately if
the key requires a passphrase:

```bash
printf 'test\n' > /tmp/checksum.sha256
UPDATE_SIGNING_KEY="$(cat update-signing-2026-10)" \
  scripts/sign-checksum.sh /tmp/checksum.sha256 /tmp/checksum.sha256.sig
```

You can also check the key without signing:

```bash
ssh-keygen -y -P '' -f update-signing-2026-10 >/dev/null
```

If that fails with `incorrect passphrase supplied to decrypt private key`, use a
passphrase-free copy for the CI secret or a signing runner with an SSH agent.

There is no separate verify-only command. The same verification path runs at the
start of `install`; to exercise a signature without touching the real install,
point the tool at a throwaway root and state directory with `--root`,
`--state-dir`, `--log`, `--systemd-dir`, and `--no-restart`.

## 6. Cutting, building, and signing a release

CI builds the base and release `.deb` packages and creates or updates the draft
release. The only manual gates are triggering the version bump, signing the
checksums, and publishing the draft.

### Release checklist at a glance

1. Run **Actions → Bump version** and enter the next `X.Y.Z`.
2. Let the bump PR pass CI and auto-merge.
3. Wait for **Build and Release** to build the base `.deb` packages and the
   arm64 release `.deb`, and to create or update the draft release `vX.Y.Z`.
4. Run **Sign Release Checksums** for `vX.Y.Z` and approve the
   `release-signing` environment.
5. Review and test the draft, then publish it.

The rest of this section explains each step.

The release tag and `Cargo.toml` use `X.Y.Z`. Builds use
`X.Y.Z-<short-sha>`:

- The base package is `photo-frame-manager`, built for `amd64` and `arm64` and
  renamed `photo-frame_X.Y.Z-<short-sha>_<arch>.deb`. It contains shared config,
  directories, and the `/usr/bin/photo-frame-update` wrapper.
- The arm64 release package is `photo-frame-release-X.Y.Z-<short-sha>`, installer
  file `photo-frame-release-X.Y.Z-<short-sha>-arm64.deb`. It uses
  `X.Y.Z-<short-sha>` as its release version and
  `major * 1_000_000 + minor * 1_000 + patch` as its sequence, so version `0.2.0`
  is sequence `2000`. Every main commit with the same `X.Y.Z` has the same
  sequence but a different release directory.
- A fresh install installs the base package and the release package; the release
  postinst adopts the initial release. The first later `install` records that
  initial release as `previous`.

### Before the first release

1. Generate the update key and add its `packaging/update-keys/<key-id>.pub`
   file (section 5). Rebuild so the updater in the release package trusts it.
2. Configure the `release-signing` environment (see
   [Workflow behavior](#workflow-behavior)). Add the OpenSSH private key as an
   environment secret:
   ```bash
   gh secret set UPDATE_SIGNING_KEY --env release-signing \
     < update-signing-2026-10
   ```
   Until the public key is pinned, every `photo-frame-update install` fails
   closed.
3. Configure the repository settings used by the bump workflow:
   - GitHub App secrets `APP_CLIENT_ID` and `APP_PRIVATE_KEY` with Contents and
     Pull requests write access.
   - Auto-merge enabled.
   - A `dependencies` label.

### 1. Trigger the version bump

Run **Actions → Bump version** with the next `X.Y.Z` version. The workflow:

- validates that the new version is semver and greater than the current one,
- updates `Cargo.toml` and syncs the root package entry in `Cargo.lock`,
- creates the `bump-version-X.Y.Z` branch and a signed commit as the GitHub App
  bot using `peter-evans/create-pull-request` (`sign-commits: true`),
- opens a PR labeled `dependencies`,
- enables squash auto-merge.

The PR runs the normal CI checks. Merging it puts the new version on `main` and
triggers `build.yml`. Do not hand-edit the version unless the bump workflow is
unavailable; the merge must still land on `main`.

### 2. Let CI build and open the draft release

On every push to `main`, `build.yml` first checks whether `vX.Y.Z` is already
published. If it is, the build is a no-op. Otherwise it:

- builds `amd64` and `arm64` base `.deb` packages,
- builds the `arm64` release `.deb` package and its `.deb.sha256` sidecar,
- creates the draft release `vX.Y.Z` if it does not exist, or replaces the
  assets on the existing draft,
- uploads the base `.deb` files, release `.deb`, and checksum to the draft.

The release package assets are named:

```text
photo-frame-release-<X.Y.Z>-<short-sha>-arm64.deb
photo-frame-release-<X.Y.Z>-<short-sha>-arm64.deb.sha256
```

A push that only adds dependency updates keeps the current version and updates
the current draft. Once `vX.Y.Z` is published, later pushes at that version do
nothing; bump the version to start the next release.

### 3. Sign the checksums

Run the **Sign Release Checksums** workflow (`.github/workflows/sign.yml`) with
the release tag, from the Actions UI or:

```bash
gh workflow run sign.yml -f tag=v0.2.0
```

Approve the `release-signing` environment deployment when prompted. The workflow
downloads every `*.sha256` asset from the release, signs each one with
`scripts/sign-checksum.sh`, and uploads the resulting `*.sha256.sig` assets with
`--clobber`. Only the release package has a `.sha256` sidecar; the base package
does not.

Putting unrelated `.sha256` assets on the release will make the workflow sign
them too, which is harmless but noisy.

### 4. Verify and publish

Confirm the signed draft has the expected assets:

```bash
gh release view v0.2.0 --json assets --jq '.assets[].name'
```

Expect both base `.deb` files, the release package, its `.deb.sha256`, and the
`.deb.sha256.sig`. Draft release assets are not public, so download the signed
release package and both sidecars on your local machine and copy them to the
frame:

```bash
make fetch-draft-deb                 # uses the Cargo.toml version
# or: make fetch-draft-deb VERSION=0.2.0
```

The target downloads `photo-frame-release-*-arm64.deb`, `.deb.sha256`, and
`.deb.sha256.sig` from the signed draft into a new temp directory, verifies the
checksum, and prints the `scp` and `install` commands. Pass `DRAFT_OUT=dist/draft`
to keep them in a fixed directory. The draft must already have been signed by
the Sign Release Checksums workflow; the target fails with a clear message if
the signature asset is missing.

Copy the three files to the frame and install them locally:

```bash
scp /tmp/photo-frame-draft.*/photo-frame-release-* admin@photo-frame:
ssh admin@photo-frame
sudo photo-frame-update install ~admin/photo-frame-release-0.2.0-abc1234-arm64.deb
sudo photo-frame-update status
sudo photo-frame-update list
```

The install must pass verification, install the new release package, flip
`current`, reconcile the unit links, and pass the 30-second health check. If it
fails, the previous release and package should still be active and intact.

Publish the draft after the signature and a test install are good:

```bash
gh release edit v0.2.0 --draft=false
```

Because the tested artifact is the exact asset published, the test frame already
has that release installed and does not need to reinstall it. Keep the previous
release package on disk; `photo-frame-update rollback` returns to it.

### What is automated and what is not

Automated:

- version bump PR creation and auto-merge,
- base `.deb` builds for both architectures,
- the arm64 release `.deb` and its `.deb.sha256`,
- creating or updating the draft release and replacing stale draft assets.

Still manual:

- triggering the version bump workflow (the PR auto-merges after checks pass),
- running the signing workflow and approving the protected environment,
- reviewing and publishing the draft release,
- installing on the frame.

The release package is only built for `arm64`; the `amd64` base package is for
development and is not an update target. Signing stays manual so the update key
is never available to the build job.

### Workflow behavior

`sign.yml` has these properties:

- Trigger: `workflow_dispatch` only, with a required `tag` input.
- Environment: `release-signing`.
- Permissions: top level `contents: read`, the sign job `contents: write` so it
  can upload signatures.
- It checks out the repository to get `scripts/sign-checksum.sh`, with
  `persist-credentials: false`.
- It uses the runner's `ssh-keygen -Y sign`.
- It runs `gh release download "$TAG" --pattern '*.sha256' --dir dist`.
- It fails if the release has no checksum assets.
- It uploads `dist/*.sha256.sig` back to the same release.

The `release-signing` environment must be configured before the first run:

1. Create an environment named `release-signing`.
2. Add required reviewers. A signing run then waits for a human approval.
3. Restrict deployment to protected branches or tags as appropriate for the
   repository. The workflow is manual, so the environment is the only gate.
4. Add `UPDATE_SIGNING_KEY` as an environment secret holding the OpenSSH
   private key. It must be usable without an interactive passphrase in CI.
5. Pin every action to a full commit SHA. The workflow already pins
   `actions/checkout`.

Pull requests do not run this workflow, and environment secrets are not exposed
to pull requests from forks, so there is no fork path to the key.

### What CI signing does and does not protect

CI is the build-integrity trust anchor. The signing key protects the artifact
between the signing job and the device. It does not make the build trustworthy.

A compromised build machine, a malicious dependency, or a bad commit merged to a
release tag produces a package that the signing job will sign without complaint.
The signature proves "this came from our release process", not "this is safe".
Keeping the key in a protected environment with a required reviewer limits the
damage: the key is not present in the build, every use leaves an approval and a
workflow log entry, and a stolen repository token alone cannot sign anything.
That is a real improvement, and it is still not a defence against a compromised
repository or a malicious maintainer.

If that residual risk becomes unacceptable, the next steps are a key that cannot
be exported (cloud KMS or a PKCS#11 HSM) or a self-hosted signing runner on a
machine the build job cannot reach. Both remove key material from GitHub. Neither
removes the fact that whatever gets signed is what the build produced.

## 7. Key rotation

Rotation adds a new key while the old one still works, ships the new key list
inside a release the old key signed, and removes the old key only after the
device has installed that release.

1. Generate a new key pair and give it a new ID, for example `2027-04`.
2. Add its `packaging/update-keys/2027-04.pub` file, keeping the old entry.
   Rebuild `photo-frame-update`.
3. Build a release package containing the new updater with both keys.
4. Sign that release package's `.deb.sha256` with the **old** key and publish it
   as usual.
5. Install it on the device. `photo-frame-update keys` now prints both IDs.
6. Replace `UPDATE_SIGNING_KEY` in the `release-signing` environment with the
   new private key.
7. Sign subsequent releases with the new key. Devices that installed step 4
   accept them. A device that skipped step 4 cannot verify them and stays on its
   current release, which is the intended fail-closed behavior.
8. After the overlap, build and sign a release that deletes the old
   `packaging/update-keys/<key-id>.pub` file. Devices that install it now trust
   only the new key.
9. Retire the old private key.

The overlap exists because a device can only learn a new key from a release it
already trusts. Keep it long enough to install step 4. There is no expiry date:
a key stays trusted until a release removes it.

## 8. Key compromise, loss, and recovery

### Private key compromised

Rotation through the old key does not help by itself: an attacker with the key
can sign a release package that adds their own key, and the device cannot tell
that release from yours.

- Remove the key from the `release-signing` environment and rotate the secret.
- Treat every artifact signed after the suspected leak as hostile.
- If a second, offline-held key is already in `packaging/update-keys/`, use it
  to sign a recovery release that installs a clean key list.
- Otherwise, reflash the device from a known-good SD card and install freshly
  signed base and release packages.

There is no online revocation and no expiry to fall back on. The device keeps
running the release it has, so a compromised key does not stop the slideshow; it
only removes your ability to ship a trustworthy update until you recover.

### Private key lost

Nothing breaks on the device. You cannot sign a new release the device will
accept until you restore the key from backup, use a second trusted key, or
reflash with a new key list.

### Recovery key

There is no dedicated recovery mode in `photo-frame-update`. A second `.pub`
file, with its private half kept offline and never added to CI, is an optional
manual recovery mechanism: add it ahead of time, then use it to sign a release
that installs a clean key list if the CI key is lost or leaked. This is not
implemented as a separate feature. If you do not provision a second key, the
only path back is a reflash.

### Reflash fallback

Reflashing costs the index, cursors, and any config that was not backed up.
Photos are on their own partition and survive a rootfs reflash if the partition
layout is preserved, but keep a copy of `/etc/photo-frame/config.toml` somewhere
else before you start.

## 9. What is not protected

| Area | Why it is out of scope |
|------|------------------------|
| Kernel, firmware, bootloader | Release packages do not contain them. A kernel CVE is fixed by apt or by the manual kernel update described below. |
| OS packages | libc, OpenSSL, ImageMagick, and everything else in the rootfs come from Debian and DietPi. |
| Physical access to the SD card | The boot partition is unauthenticated, the root filesystem is unencrypted, and the sequence floor is a JSON field. Someone with the card can replace the kernel, edit the key list in the updater binary, or lower the floor and reinstall an old signed package. |
| CI compromise | The signature says the release process produced the artifact, not that the artifact is safe. |
| A malicious maintainer or a merged backdoor | Same trust boundary as CI. |
| Photos at rest | The photos partition is not encrypted. Theft of the card exposes the library. |
| The admin UI in transit | Config mode is plain HTTP on the LAN. It is unchanged by the update tool and remains LAN-only. |
| Denial of service | An attacker who can reach the device can stop it. The update design protects integrity and recoverability, not uptime. |

The anti-rollback floor stops network downgrades and accidental downgrades. It
does not stop a physical attacker, and it should not be described as if it does.

The boot guard is userspace and runs after the app services. It detects an
unhealthy release and reverts it; it cannot prevent that release from starting
once. A corrupt root filesystem or boot partition still needs a reflash.

## 10. OS security updates and kernel cadence

The OS is DietPi on Debian. Security fixes come from apt, not from release
packages.

`unattended-upgrades` handles Debian security updates:

```bash
sudo apt install -y unattended-upgrades needrestart
sudo dpkg-reconfigure --priority=low unattended-upgrades
```

Configuration that matters in `/etc/apt/apt.conf.d/50unattended-upgrades` and
`20auto-upgrades`:

- Enable the security origin only. Do not pull in stable-updates or backports
  automatically.
- `Unattended-Upgrade::Automatic-Reboot "false";` so a photo frame never reboots
  itself in the middle of the evening.
- Set `needrestart` to automatic mode so services that link a patched library are
  restarted. Do not let it restart the kernel for you:

  ```bash
  echo '$nrconf{restart} = "a";' | sudo tee /etc/needrestart/conf.d/photo-frame.conf
  ```

- Hold the kernel, firmware, and bootloader packages so an unattended run cannot
  change them:

  ```bash
  sudo apt-mark hold raspberrypi-kernel raspberrypi-bootloader \
    linux-image-* firmware-*
  ```

  Package names differ between Raspberry Pi OS releases and plain Debian. Check
  `dpkg -l | grep -E 'raspberrypi|linux-image|firmware'` on the image in use and
  hold the kernel, firmware, and bootloader packages that actually exist there.

There is no custom maintenance timer and no self-written update service. apt does
this job. A second scheduler running `apt-get upgrade` on a timer is one more
thing that can race the first one.

Kernel, firmware, and bootloader updates are manual, roughly twice a year, over
the VPN:

1. Confirm a known-good SD card image is within reach, with the current release
   on it.
2. Connect over the VPN and check free space and the current kernel version.
3. Unhold the kernel, firmware, and bootloader packages.
4. Install the updates, then reboot explicitly.
5. Verify the services, the panel, and the logs.
6. Re-hold the packages.

If the device does not come back, swap in the known-good card and investigate the
old one offline. This is why the manual step exists: a kernel update is the one
change that the boot guard cannot roll back.

## 11. Remote access and remote updates

The frame is administered over a mesh VPN. Tailscale or a self-hosted Headscale
or NetBird deployment all work; the requirement is a private overlay network with
per-device keys, not a port forward.

SSH policy:

- `sshd` listens on loopback and the VPN interface only.
- The firewall drops TCP/22 from the LAN interface. Being on the same Wi-Fi is
  not sufficient to reach SSH.
- `PermitRootLogin no`, `PasswordAuthentication no`, and
  `KbdInteractiveAuthentication no`. Keys only.
- A dedicated `admin` user with its own key. No shared accounts.
- `sudo` is scoped to the updater:

  ```
  admin ALL=(root) NOPASSWD: /usr/bin/photo-frame-update
  ```

  That path is the wrapper installed by the base package, and it execs
  `/opt/photo-frame/current/bin/photo-frame-update`, so it always runs the
  active release's updater. Scoping sudo keeps the admin user from running
  arbitrary commands as root, but it does not make the updater harmless: the
  updater installs signed packages as root, and the signature check is what
  makes that safe.

Config mode's admin server stays LAN-only. It is a setup flow with a rotating
password served over plain HTTP, and it has no business being reachable over the
VPN from a remote network. Do not add a VPN listener for it.

A remote update looks like this:

```bash
scp photo-frame-release-0.2.0-arm64.deb* admin@photo-frame:
ssh admin@photo-frame
sudo /usr/bin/photo-frame-update install \
  ~admin/photo-frame-release-0.2.0-arm64.deb
sudo /usr/bin/photo-frame-update status
```

`~admin` is expanded by the admin user's shell before `sudo` runs, so the root
process sees a normal path. All three files are needed: the `.deb` and both
sidecars.

The health check runs locally, so a dropped VPN connection after the install
starts does not leave the device in a half-activated state. Reconnect and read
`status` and the audit log if the session ends early.

## 12. Troubleshooting and audit

### Where things live

```
/opt/photo-frame/
  releases/<version>/bin/photo-frame-manager
  releases/<version>/bin/photo-frame-display
  releases/<version>/bin/photo-frame-update
  releases/<version>/systemd/photo-frame-*.service
  current -> releases/<version>
  .staging/                    # root-only, never active

/etc/systemd/system/
  photo-frame-*.service        # symlink through /opt/photo-frame/current/systemd/
  multi-user.target.wants/     # enablement symlinks for the same units

/var/lib/photo-frame/update/
  state.json                   # root-only, mode 0600
  update.log                   # append-only audit log, root-only, mode 0600
```

`state.json` looks like this:

```json
{
  "current": "0.2.0",
  "previous": "0.1.0",
  "last_good": "0.2.0",
  "pending": null,
  "sequence": 7
}
```

A pending install adds:

```json
"pending": {
  "from": "0.1.0",
  "to": "0.2.0",
  "sequence": 7,
  "key_id": "2026-10",
  "source": "https://github.com/dmikusa/photo-frame/releases/download/v0.2.0/photo-frame-release-0.2.0-arm64.deb",
  "started_at": "2026-10-26T18:12:03Z"
}
```

The release package `postinst` runs `adopt` once on a fresh install to create
`current`, unit symlinks, state, and service start. After that the updater owns
the symlink and state; later release package installs are inert and base package
upgrades never touch `current`.

Installed release packages can be inspected with:

```bash
dpkg -l 'photo-frame-release-*'
```

### Audit log

`/var/lib/photo-frame/update/update.log` holds the install audit trail. It lives
beside `state.json` on persistent storage rather than under `/var/log`, which may
be a tmpfs (such as DietPi's RAMlog). One line per install, rollback, guard, or
adopt action, with whitespace-free fields:

```
2026-10-26T18:12:03Z action=install from=0.1.0 to=0.2.0 version=0.2.0 sequence=7 key_id=2026-10 source=https://github.com/dmikusa/photo-frame/releases/download/v0.2.0/photo-frame-release-0.2.0-arm64.deb result=success
```

URL queries and fragments are stripped before logging, and whitespace or control
characters in a value become `_`. Failures add `detail=...`.

The operational logs stay on tmpfs and are lost on reboot:

- `/tmp/photo-frame.log` for the manager
- `/tmp/photo-frame-display.log` for the display app

Each app logs its release version in its startup line (the release directory
name when running from `/opt/photo-frame/releases/<version>`, or the build
version for local development). This lets you match a restart in the tmpfs logs
to an install or rollback entry in `/var/lib/photo-frame/update/update.log`.

### Common failures

| Message | Cause |
|---------|-------|
| `no trusted update keys are baked into this build; refusing to verify` | `packaging/update-keys/` is empty. Add a `.pub` file and rebuild the updater. |
| `signature key id '…' is not trusted by this build` | The package was signed with a key this build does not have, usually a rotation that has not shipped. |
| `signature verification failed for key '…'` | Wrong key or a corrupted `.sha256.sig`. |
| `SHA-256 mismatch for …` | The `.deb` does not match the `.deb.sha256` file, or `--sha256` was wrong. |
| `checksum sidecar must contain exactly one line` | The `.sha256` file has extra lines. Regenerate it with `sha256sum`. |
| `package '…' is not a photo-frame release package` / `does not match version` | Not a release package, or the package name and `Version` disagree. Rebuild with `scripts/build-release-deb.sh`. |
| `package control metadata is missing X-Photo-Frame-Sequence` | The release package was built without the required custom sequence field. |
| `package targets architecture '…', this system requires '…'` | Wrong release architecture; use the `arm64` package on the Pi. |
| `release … already exists in /opt/photo-frame/releases` | The same version is current, previous, `last_good`, or pending. Bump the version; unreferenced leftovers are cleaned up automatically. |
| `package sequence … is lower than installed sequence …; refusing downgrade` | The sequence is below the floor. Build with a higher sequence. |
| `package requires at least version …, but … is installed` | `X-Photo-Frame-Min-Version` is newer than the active release. |
| `--sha256 is required when installing from an HTTPS URL` | Add the digest from the release notes. |
| `only https:// URLs are accepted` / `refusing to follow a redirect to a non-HTTPS URL` | Use the HTTPS release asset URL, or install from a local file. |
| `no previous release is recorded; nothing to roll back to` | Only one release is installed, or state was reset. |
| `previous release … is missing from …` | `gc` or a manual delete removed the fallback. Reinstall a release package. |
| `previous release … package … is not installed` | The old package was purged while its directory still existed. Reinstall it or update forward. |
| `previous release … is already current` | `previous` and `current` point at the same release. |
| `… (waited 30s)` | The health check failed. Read the rest of the message, then `state.json` and the tmpfs logs. |
| `release … is unhealthy and there is no previous release to revert to` | The guard could not roll back because no fallback directory exists. |
| `failed to install package …: apt-get failed …; dpkg fallback failed …` | Package installation failed; `current` is unchanged. Check disk space and dpkg state. |

### If the panel is blank after an update

```bash
systemctl status photo-frame-update-guard.service
sudo photo-frame-update status
sudo cat /var/lib/photo-frame/update/state.json
sudo tail -n 20 /var/lib/photo-frame/update/update.log
```

The guard runs after the app units, so it can revert a release that starts but is
unhealthy. If the guard itself did not run, check that
`photo-frame-update-guard.service` is enabled, that its symlink in
`/etc/systemd/system/` resolves through `/opt/photo-frame/current/systemd/`, and
that `/opt/photo-frame/current` resolves to a directory.
