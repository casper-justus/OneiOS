/* SPDX-License-Identifier: MIT */
#ifndef ONEIOS_ULTRA_ISLAND_GEOMETRY_H
#define ONEIOS_ULTRA_ISLAND_GEOMETRY_H

#include <stdbool.h>

#define ULTRA_ISLAND_DEFAULT_OFFSET (-5.5)
#define ULTRA_ISLAND_DEFAULT_SCALE 0.50

typedef enum {
    ULTRA_ISLAND_STANDARD,
    ULTRA_ISLAND_PUNCH_DOT,
    ULTRA_ISLAND_OFF,
} ultra_island_mode;

typedef struct { double x, y, width, height; } ultra_island_rect;

typedef struct {
    ultra_island_mode mode;
    double top_offset_pt;
    double compact_scale;
    bool hide_active;
} ultra_island_preferences;

typedef struct {
    ultra_island_rect frame;
    double alpha;
} ultra_island_layout;

bool ultra_island_supported_model(const char *model);
ultra_island_rect ultra_island_cutout(double width, double height);
ultra_island_layout ultra_island_compute(double width, double height, ultra_island_rect stock,
    double alpha, bool active, ultra_island_preferences preferences);

#endif
