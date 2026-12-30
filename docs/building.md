# Building

## Makefile Options

```bash
make              # C display app + Rust manager (native)
make c            # C app only
make rust         # Rust manager only
make deb          # Build Debian package (requires cargo-deb)
make release-deb VERSION=0.2.0 SEQUENCE=2000  # Build an unsigned versioned release .deb
make fetch-draft-deb  # Download a signed draft release .deb for testing
make test         # Rust tests + C build/lint in a container
make test-rust    # Rust tests only
make test-c       # C build + lint in a container
make clean        # Clean everything
make run-display  # Runs the C display app
make run-manager  # Runs the Rust manager app
make dev-ui       # Runs the config-mode admin UI locally on loopback
make setup-debian # Install build/runtime dependencies on Debian
make setup-cargo  # Install required cargo plugins (cargo-deb)
```

## C display app requirements

Needs: `gcc`, `libdrm-dev`, `libegl1-mesa-dev`, `libgbm-dev`

## Rust manager app requirements

Needs: `rustup` & stable Rust toolchain. Also needs `libssl-dev` and `pkg-config` to
build the `native-tls` backend used for HTTP requests, plus `unzip` for font extraction.

Before building, download the embedded font:

```bash
make font
```

This downloads DejaVu Sans TTF from GitHub releases and verifies its SHA256 hash. The font is embedded in the Rust binary via `include_bytes!()` at compile time. Only needed once (or when running `make clean`).

## App release packages

`make release-deb VERSION=0.2.0 SEQUENCE=2000` builds an unsigned release
package at `dist/release/photo-frame-release-0.2.0-arm64.deb` plus a
`sha256sum`-format `.deb.sha256` sidecar (`ARCH=`, `MIN_VERSION=`, and
`RELEASE_OUT=` override the defaults). The target depends on the normal Rust and
C builds and calls `scripts/build-release-deb.sh`. The base
`photo-frame-manager` `.deb` is still built with `make deb` / `cargo deb`.

`make fetch-draft-deb` requires the authenticated `gh` CLI. It finds the draft
release (defaulting to the `Cargo.toml` version, or pass `VERSION=`/`TAG=`),
downloads the signed arm64 release `.deb` and both sidecars into a temp
directory, verifies the checksum, and prints the `scp` and `install` commands.

CI builds the same release package for `arm64` and uploads it to the draft
release; the local target is for testing. Release packages are unsigned by
design. Sign the `.deb.sha256` sidecar with `scripts/sign-checksum.sh`;
production releases sign it in the protected `release-signing` GitHub
environment. A device only accepts a package signed by a key in
`packaging/update-keys/*.pub` (empty in this repo until the owner adds theirs).
See `docs/updates.md` for the full release checklist.

## Debian VM with GPU acceleration (UTM/QEMU)

For testing/development, I work on a Debian VM. For smooth fades, enable VirGL in your VM:

1. I run on MacOS and use UTM. In UTM, edit the VM settings, go to Display. From the drop down, pick an option that includes GPU. There were a few on my MacBook Pro, I went with `virtio-gpu-gl-pci (GPU Supported)`.
2. In the VM:

```bash
sudo apt update
sudo apt install -y gcc make libdrm-dev libegl1-mesa-dev libgbm-dev mesa-utils
```

3. Check acceleration:

```bash
eglinfo | grep -i "renderer"
# You want "virgl (ANGLE ...)" for host GPU acceleration
# "llvmpipe (...)" means CPU rendering; fades will be jerky & consume lots of CPU
```
