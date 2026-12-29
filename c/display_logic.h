// Photo Frame Display — DRM/GBM/EGL digital photo frame.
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

#ifndef DISPLAY_LOGIC_H
#define DISPLAY_LOGIC_H

#include <stddef.h>

#define DEFAULT_FADE_DURATION  1.5f
#define DEFAULT_SKIP_FRAMES    0

/* Fallback when an image or mode has unusable dimensions (0 or negative). */
#define DEFAULT_ASPECT_RATIO   1.0f

struct display_config {
    float fade_duration;
    int skip_frames;
    /* Physical panel aspect ratio override, or 0 to use the mode aspect. */
    float screen_aspect;
};

struct display_config read_display_config(void);
void build_quad(float img_aspect, float screen_aspect, float *v);

/* Aspect ratio (width / height) of an image, or DEFAULT_ASPECT_RATIO when
 * either dimension is zero, negative, or not representable. */
float image_aspect_ratio(int width, int height);

/* Returns: 0 = slot 0, 1 = slot 1, 2 = pending, 3 = drop */
int select_image_destination(int slot0_occupied, int slot1_occupied, int has_pending);

/* 1 when losing the control connection should resume the slideshow.
 * Intentional shutdown (running == 0) never auto-resumes. */
int control_loss_should_resume(int running, int paused, int show_image, int show_held);

/* Protocol parser callback. Returns 1 if accepted, 0 if rejected (backpressure). */
typedef int (*protocol_cmd_handler)(const char *path, void *ctx);

/* Parse newline-delimited protocol buffer.
 * Returns bytes consumed. Sets *paused = 1 if handler returned 0.
 * Caller must memmove remaining bytes. */
size_t parse_protocol_buffer(const char *data, size_t len,
    protocol_cmd_handler handler, void *ctx,
    int *paused);

#endif
