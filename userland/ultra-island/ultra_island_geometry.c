/* SPDX-License-Identifier: MIT */
#include "ultra_island_geometry.h"

#include <math.h>
#include <string.h>

static double clamp(double value, double lo, double hi)
{
    return fmax(lo, fmin(value, hi));
}

bool ultra_island_supported_model(const char *model)
{
    return model && (strncmp(model, "SM-S928", 7) == 0 ||
        strncmp(model, "SM-S938", 7) == 0 || strncmp(model, "SM-S948", 7) == 0);
}

ultra_island_rect ultra_island_cutout(double width, double height)
{
    /* SM-S938U survey in s25u-ui, with the same QHD+ geometry on SM-S928.
     * Smaller tiers scale the physical lens. SM-S948 uses this family profile. */
    double ratio;
    if (fabs(width - 480.0) <= 2.0 && fabs(height - 1040.0) <= 2.0)
        ratio = 1.0;
    else if (fabs(width - 440.0) <= 2.0 &&
        (fabs(height - 2860.0 / 3.0) <= 2.5 || fabs(height - 956.0) <= 2.0))
        ratio = 440.0 / 480.0;
    else if (fabs(width - 360.0) <= 2.0 && fabs(height - 780.0) <= 2.0)
        ratio = 0.75;
    else
        return (ultra_island_rect){0};

    double diameter = 23.0 * ratio;
    return (ultra_island_rect){(width - diameter) * 0.5, 6.7 * ratio, diameter, diameter};
}

ultra_island_layout ultra_island_compute(double width, double height, ultra_island_rect stock,
    double alpha, bool active, ultra_island_preferences preferences)
{
    ultra_island_layout result = {stock, alpha};
    ultra_island_rect lens = ultra_island_cutout(width, height);
    if (lens.width == 0.0 || preferences.mode == ULTRA_ISLAND_STANDARD)
        return result;

    if (preferences.mode == ULTRA_ISLAND_OFF) {
        if (!active || preferences.hide_active)
            result.alpha = 0.0;
        return result;
    }

    if (preferences.mode != ULTRA_ISLAND_PUNCH_DOT || (active && !preferences.hide_active) ||
        !isfinite(stock.y) || !isfinite(stock.width) || !isfinite(stock.height) ||
        stock.width <= 0.0 || stock.height <= 0.0)
        return result;

    double scale = isfinite(preferences.compact_scale) ? preferences.compact_scale : ULTRA_ISLAND_DEFAULT_SCALE;
    double offset = isfinite(preferences.top_offset_pt) ? preferences.top_offset_pt : ULTRA_ISLAND_DEFAULT_OFFSET;
    scale = clamp(scale, 0.30, 1.0);
    // Use the same reference top for both curtains and the activity container. A
    // 24 pt pill over a 23 pt lens used to leave just 1 pt of slider travel.
    double top = clamp(11.0 + offset, 0.0, lens.y);
    double pill_height = clamp(stock.height * scale, fmax(24.0, lens.y + lens.height - top), height);
    double pill_width = clamp(stock.width * scale, pill_height, width);
    result.frame = (ultra_island_rect){(width - pill_width) * 0.5, top, pill_width, pill_height};
    return result;
}
