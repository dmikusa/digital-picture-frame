# Packaging & CI Plan for photo-frame

## Goal

Build `.deb` packages for `amd64` and `arm64` on every push to `main`, attach them to a
GitHub release, and make the application installable on Debian-based systems with
systemd.

## Build Environment

We run the entire build inside an `ubuntu:22.04` Docker container on GitHub Actions.
This pins the build environment to glibc 2.35 and system OpenSSL 3 (`libssl3`),
ensuring forward compatibility with:

- Ubuntu 22.04+ (Jammy)
- Debian 12+ (bookworm)
- Debian 13 (trixie)
- Raspberry Pi OS (bookworm-based)
- DietPi (bookworm-based)

Debian 11 (bullseye, glibc 2.31) is no longer targeted: it reached end of life and its
`deb.debian.org` packages are gone, and it ships OpenSSL 1.1 (`libssl1.1`). Building for
it required dynamically linking `libssl1.1`, which does not exist on any current target.
Ubuntu 22.04 is still in standard support (until May 2027, ESM until May 2032) and gives
a glibc 2.35 / `libssl3` baseline that also runs on Debian 12/13 and Pi OS/DietPi
bookworm+. The C test container (`c/Containerfile`) is separate and builds on Debian 12
because it only runs tests and produces no distributable artifacts.

| Runner | Container | Target Arch |
|--------|-----------|-------------|
| `ubuntu-22.04` | `ubuntu:22.04` | amd64 |
| `ubuntu-22.04-arm` | `ubuntu:22.04` | arm64 |

Both runners do a **native** build (no cross-compilation), avoiding linker and toolchain
complexity.

## Versioning Strategy

- The source of truth is `version` in `Cargo.toml` (currently `0.1.0`).
- `bump-version.yml` is a manual workflow that opens a PR for the next version and
  enables squash auto-merge. It updates `Cargo.toml` and the root package entry
  in `Cargo.lock`.
- CI appends the 7-character git commit hash: `0.1.0-abc1234`.
- CI uses `cargo deb --deb-version 0.1.0-abc1234` — no `Cargo.toml` mutation needed.
- The release tag is `v${BASE_VERSION}` (e.g., `v0.1.0`). CI creates the tag and
  draft release when the first build for that version runs.
- The release package uses the same full version (`0.1.0-abc1234`) and derives
  its anti-rollback sequence from the semver parts:
  `major * 1_000_000 + minor * 1_000 + patch`.
- Once `v${BASE_VERSION}` is published, pushes at that version build nothing.
  Bump the version to start the next release.

## Workflows

### 1. `ci.yml`

**Triggers:** `pull_request`, `push` to `main`

**Jobs:**
- `cargo test`
- `cargo clippy`
- `make test` (which runs `cargo test`)

Runs on `ubuntu-latest` (amd64 only — sufficient for Rust tests).

### 2. `bump-version.yml`

**Trigger:** manual `workflow_dispatch` with a `version` input.

Validates semver and that the new version is greater than the current one, bumps
`Cargo.toml`, syncs the root package in `Cargo.lock`, pushes
`bump-version-<version>`, opens a PR labeled `dependencies`, and enables squash
auto-merge. It uses `RENOVATE_TOKEN` so the merge triggers `build.yml`.

### 3. `build.yml`

**Triggers:** `push` to `main` only

**Check job:**
1. Compute base version, full version (`base-<short-sha>`), and update sequence
   from the semver parts.
2. If `v${BASE_VERSION}` is already published, skip the build. A draft or
   missing release builds.

**Matrix:**
- Job A: `ubuntu-22.04` → amd64 `.deb`
- Job B: `ubuntu-22.04-arm` → arm64 base `.deb` and the arm64 release `.deb`

**Steps per job:**
1. Install system deps: `build-essential`, `pkg-config`, `libdrm-dev`,
   `libegl1-mesa-dev`, `libgbm-dev`, `libssl-dev`, `curl`, `git`, `unzip`
2. Install Rust via rustup (stable toolchain)
3. Download the embedded font: `make font`
4. Build C display app: `make c`
5. Build Rust manager: `cargo build --release --locked`
6. Install `cargo-deb`
7. Build `.deb`: `cargo deb --deb-version $FULL_VERSION`
8. On arm64, build the release package:
   `scripts/build-release-deb.sh --version $FULL_VERSION --sequence $SEQUENCE`
9. Upload the base `.deb` and, on arm64, the release `.deb` + `.sha256` as artifacts

**Release job (depends on check and both matrix jobs):**
1. Download the base `.deb` artifacts and the arm64 release `.deb` + `.sha256`.
2. Create the draft release `v${BASE_VERSION}` if it does not exist.
3. If it is already a draft, delete its old assets and replace them with this
   build's assets.
4. Leave a published release alone.

**Concurrency:** `group: release`, `cancel-in-progress: false` — queues builds so
an in-flight run cannot be interrupted while updating a draft release.

## Packaging

### Tool: `cargo-deb`

We use `cargo-deb` because the Rust manager is the primary Cargo project. It generates
a standard Debian package with minimal boilerplate.

**`[package.metadata.deb]` in `Cargo.toml`:**
- `name`: `photo-frame-manager`
- `maintainer`: `Daniel Mikusa <dan@mikusa.com>`
- `depends`: `$auto, imagemagick, libdrm2, libegl1, libgbm1`
- `recommends`: `usbmount` (optional — any auto-mount solution that mounts under `/media` works)
- `assets`: shared config files, env file, and the `/usr/bin/photo-frame-update` wrapper. Release binaries and systemd units are shipped by `scripts/build-release-deb.sh` in `photo-frame-release-*` packages under `/opt/photo-frame/releases/<version>/`.
- `maintainer-scripts`: `packaging/deb-scripts/`

### Systemd Units

Two separate services:

**`photo-frame-display.service`** — C display app
- `Type=simple`
- `ExecStart=/usr/bin/photo-frame-display`
- `EnvironmentFile=/etc/photo-frame/display.env`
- `User=photo-frame`, `Group=video`
- `Restart=on-failure`

**`photo-frame-manager.service`** — Rust manager
- `Type=simple`
- `ExecStart=/usr/bin/photo-frame-manager /etc/photo-frame/config.toml`
- `User=photo-frame`
- `Restart=on-failure`
- `After=photo-frame-display.service`
- `Wants=photo-frame-display.service`

### Dedicated User

The `postinst` maintainer script creates a system user:

```bash
id -u photo-frame &>/dev/null || useradd -r -s /bin/false -G video photo-frame
```

The `video` group grants access to `/dev/dri/card0` on standard Debian-based systems.
If your system has custom udev rules, you can fall back to `User=root` in the display
service (documented in README).

The `postinst` also:
- Creates `/var/lib/photo-frame/photos` and `chown`s to `photo-frame:photo-frame`
- Runs `systemctl daemon-reload`
- Enables both services
- Starts both services (on fresh install)

### Default Config Files

**`/etc/photo-frame/config.toml`** (conffile):
```toml
# Required: directory where photos are stored and imported. Must exist.
photos_dir = "/var/lib/photo-frame/photos"

# Required: socket the display app creates for image paths (IMG).
display_socket_path = "/run/photo-frame/photo-frame.sock"

# Optional: socket the display app creates for control commands. Default shown.
control_socket_path = "/run/photo-frame/control.sock"

# Required: display resolution in "WxH" format. Used for import resizing.
native_resolution = "1920x1080"

# Optional: aspect ratio handling. "fit" (default) = letterbox, "fill" = crop to center.
aspect_ratio_mode = "fit"

# Optional: photos to delete per rotation cycle when disk is full. Default: 20.
batch_delete_size = 20

# Optional: max log file size in bytes before rotation. Default: 262144 (256 KiB).
log_max_size = 262144

# Optional: number of rotated log files to retain. Default: 2.
log_max_files = 2
```

**`/etc/photo-frame/display.env`** (conffile):
```bash
# Fade duration between photos in seconds. 0 = instant cut. Default: 1.5.
PHOTO_FRAME_FADE_DURATION=1.5

# Skip frames during fade to reduce CPU. 0 = every frame, 1 = every 2nd, etc. Default: 0.
PHOTO_FRAME_SKIP_FRAMES=0
```

Both are automatically marked as `conffiles` by `cargo-deb`, so `dpkg` will preserve
user modifications on package upgrades.

## Security

### External Actions Used (3, all official GitHub)

| Action | Owner | Purpose |
|--------|-------|---------|
| `actions/checkout@v6` | GitHub | Clone repo |
| `actions/upload-artifact@v7` | GitHub | Upload build artifacts |
| `actions/download-artifact@v8` | GitHub | Download artifacts in release job |

### Built-in Tools Used (no action needed)

- `gh` CLI (GitHub official, pre-installed on runners) — uploads release assets only
- `rustup` (installed from rust-lang in CI)
- `cargo-deb` (installed from crates.io in CI)

### Workflow Permissions

**`ci.yml`:**
```yaml
permissions:
  contents: read   # For checking out the repo
```

**`build.yml` (build job):**
```yaml
permissions:
  contents: read   # For checking out the repo
  actions: write    # For uploading build artifacts
```

**`build.yml` (release job):**
```yaml
permissions:
  contents: write   # For uploading release assets (only this job)
  actions: read     # For downloading artifacts
```

The `GITHUB_TOKEN` is auto-injected by GitHub, scoped to this repo only, and expires
when the job finishes. Jobs use `persist-credentials: false` on `actions/checkout` to
prevent the token from being persisted in the git config.

## Files to Create

```
.github/
  workflows/
    ci.yml
    build.yml
    bump-version.yml
    sign.yml
packaging/
  photo-frame-display.service
  photo-frame-manager.service
  config.toml
  display.env
  deb-scripts/
    postinst
    prerm
```

## Files to Modify

- `Cargo.toml` — add `[package.metadata.deb]` section
- `Makefile` — add `deb:` target
- `README.md` — add "Packaging & Installation" section

## Makefile

```makefile
deb:
	cargo deb
```

This is a convenience target for local builds. CI calls `cargo deb --deb-version ...`
directly.

## README Additions

New section covering:
1. Download `.deb` from GitHub Releases
2. `sudo dpkg -i photo-frame_*.deb`
3. The `photo-frame` user is auto-created with `video` group membership
4. Display app DRM access and the `User=root` fallback
5. Where config files live (`/etc/photo-frame/`)
6. How to configure fade duration and frame skip via `/etc/photo-frame/display.env`

## Design Decisions Preserved

This packaging does **not** violate any AGENTS.md rules:
- Display settings remain env vars (`display.env`), never added to Rust `Config`.
- No PING/PONG protocol changes.
- Socket backpressure remains kernel-buffer-only.
- Paths are canonicalized by the app as before.
- PID lock behavior is unchanged.
