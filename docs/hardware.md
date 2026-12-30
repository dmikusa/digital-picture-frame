# Hardware

## Where it runs

- Raspberry Pi Zero 2 W is the main target. The C app uses the VideoCore GPU for OpenGL ES rendering.
- Debian VM (UTM/QEMU) works too. GPU acceleration helps; without it, Mesa falls back to CPU rendering (llvmpipe) and fades get choppy.
- Other Linux boards probably work if they have DRM/GBM/EGL support and a Mesa driver. Hardware acceleration helps a lot at 1080p.

## Displays on Raspberry Pi Zero 2 W

The Raspberry Pi Zero 2 W's HDMI controller (VideoCore IV) has a maximum pixel
clock of **162 MHz**. The Linux `vc4` driver filters out modes whose pixel
clock is above that limit, even when the monitor's EDID advertises them as the
preferred/native mode.

A common example is a small portable monitor with a native 1920×1280 (3:2)
panel at 60 Hz: its EDID lists that mode at **165.36 MHz**, so Linux drops it
and falls back to 1920×1080 (16:9). The monitor's scaler then stretches the
16:9 signal to fill the 3:2 panel, making photos look horizontally squeezed.

When choosing a display for a Pi Zero 2 W, prefer one whose native/preferred
mode fits within the pixel-clock limit — typically 1920×1080 at 60 Hz, or
1920×1200 at 60 Hz with reduced blanking. Check what Linux actually exposes:

```bash
cat /sys/class/drm/card0-HDMI-A-1/modes
```

If the available mode's aspect ratio differs from the physical panel's aspect
ratio, compensate with `PHOTO_FRAME_SCREEN_ASPECT` in
`/etc/photo-frame/display.env`, set to the panel's physical `width / height`.
For example, a 3:2 panel driven at 1920×1080 needs:

```bash
PHOTO_FRAME_SCREEN_ASPECT=1.5
```

Leave it unset for normal 16:9 displays; the display app then uses the output
mode's aspect ratio. See
[config.md](config.md#display-app-environment-variables).

Forcing a custom lower-refresh mode (for example 1920×1280 at 58 Hz) to get
under the pixel-clock limit is not reliable: the monitor's scaler may reject
the custom timing. Pi 4 and newer boards have higher HDMI limits and can drive
such panels at their native mode directly.

## Safe shutdown

The photo-frame services run as the unprivileged `photo-frame` user, so each
release package ships a small root-only service,
`photo-frame-hdmi-shutdown.service`, for orderly shutdowns alongside the manager
binary. The updater links it through `/opt/photo-frame/current/systemd/`. A frame
still on the old `.tar.gz` bundle layout needs a clean reinstall with the base and
release packages once to enable it.

The supported automatic trigger is **HDMI disconnect**: set
`shutdown_on_hdmi_disconnect_seconds = 30` in `/etc/photo-frame/config.toml`. If
the HDMI connector remains `disconnected`
for that many seconds, the root service queues `systemctl poweroff --no-block`.
The service only arms after seeing the connector `connected` once, so booting
without a display does not trigger shutdown. Reconnecting before the timeout
cancels it. Because the monitor is off, wait a little longer than the configured
timeout before removing power.

Most portable-monitor buttons (screen/backlight on/off, volume) are handled
inside the monitor's scaler and do not send anything back over HDMI. The
backlight-off button keeps HDMI hot-plug asserted, so it does not trigger the
disconnect timeout. Without a wired GPIO button, HDMI disconnect is the
practical trigger.

From SSH, `sudo poweroff` is also safe; wait for the Pi to halt before removing
power.
