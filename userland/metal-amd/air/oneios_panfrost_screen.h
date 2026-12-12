/*
 * Copyright © 2026 OneiOS contributors
 * SPDX-License-Identifier: MIT
 *
 * The one call the AIR Metal library (air_metal.c) makes of the SM-A175F's GPU driver: the Panfrost
 * screen of the guest Mesa stage (src/gallium/targets/oneios-panfrost, patch 0009), Panfrost over
 * Mesa's Panfrost virtio native context (patch 0008, upstream MR !36814's VDRM backend backported),
 * its Darwin vdrm opening the guest kernel's virtio-gpu accelerator with open type 0x4149.
 * This header is only its declaration, so the Metal layer does not depend on where the guest Mesa
 * stage puts it.
 *
 * air_metal.c calls it only when Mesa was configured with -Doneios-air-screen=panfrost, which
 * userland/metal-amd/air/build.sh sets from ONEIOS_AIR_SCREEN=panfrost; a tree without it builds a
 * library whose rwa_device_open fails with a sentence instead.
 */
#ifndef ONEIOS_PANFROST_SCREEN_H
#define ONEIOS_PANFROST_SCREEN_H

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

struct pipe_screen;

/*
 * The Panfrost screen, made once per call (the Metal layer makes one per Metal device, one per
 * process). NULL when there is no GPU, with the reason in `why` (at most why_size bytes,
 * NUL-terminated): no accelerator published, no PANFROST capset (the host must serve capset 6
 * context type 5), the open refused, Panfrost declining the device, ...
 */
struct pipe_screen *oneios_panfrost_screen_create(char *why, size_t why_size);

#ifdef __cplusplus
}
#endif

#endif
