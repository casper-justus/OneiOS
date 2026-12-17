/* SPDX-License-Identifier: MIT */
#include "ultra_island_geometry.h"

#include <assert.h>
#include <math.h>
#include <stdio.h>

static const ultra_island_preferences compact = {
    ULTRA_ISLAND_PUNCH_DOT, ULTRA_ISLAND_DEFAULT_OFFSET, ULTRA_ISLAND_DEFAULT_SCALE, false,
};

static void same(double a, double b)
{
    assert(fabs(a - b) < 0.000001);
}

static void stock_frame(ultra_island_layout result, ultra_island_rect stock, double alpha)
{
    same(result.frame.x, stock.x);
    same(result.frame.y, stock.y);
    same(result.frame.width, stock.width);
    same(result.frame.height, stock.height);
    same(result.alpha, alpha);
}

static void covers(ultra_island_rect pill, ultra_island_rect lens, double width)
{
    assert(pill.y >= 0.0 && pill.y <= lens.y);
    assert(pill.y + pill.height + 0.000001 >= lens.y + lens.height);
    assert(pill.height >= 24.0 && pill.width >= pill.height && pill.width <= width);
    same(pill.x + pill.width / 2.0, lens.x + lens.width / 2.0);
}

static void test_models(void)
{
    assert(ultra_island_supported_model("SM-S928B"));
    assert(ultra_island_supported_model("SM-S938U"));
    assert(ultra_island_supported_model("SM-S948B"));
    assert(!ultra_island_supported_model("SM-S942U1"));
    assert(!ultra_island_supported_model("iPhone18,2"));
    assert(!ultra_island_supported_model(NULL));
}

static void test_default_layout(void)
{
    ultra_island_rect stock = {180, 12, 120, 36};
    ultra_island_rect lens = ultra_island_cutout(480, 1040);
    same(lens.y, 6.7);
    same(lens.width, 23);
    ultra_island_layout result = ultra_island_compute(480, 1040, stock, 0.7, false, compact);
    same(result.frame.width, 60);
    assert(result.frame.y < stock.y);
    covers(result.frame, lens, 480);
    same(result.alpha, 0.7);
}

static void test_tiers_and_clamps(void)
{
    const double widths[] = {480, 440, 440, 360};
    const double heights[] = {1040, 2860.0 / 3.0, 956, 780};
    for (unsigned i = 0; i < sizeof widths / sizeof widths[0]; ++i) {
        double width = widths[i];
        double height = heights[i];
        ultra_island_rect stock = {(width - 120) / 2, 13, 120, 38};
        ultra_island_rect lens = ultra_island_cutout(width, height);
        ultra_island_preferences low = {ULTRA_ISLAND_PUNCH_DOT, -1000, -2, false};
        ultra_island_preferences high = {ULTRA_ISLAND_PUNCH_DOT, 1000, 2, false};
        ultra_island_rect small = ultra_island_compute(width, height, stock, 1, false, low).frame;
        ultra_island_rect big = ultra_island_compute(width, height, stock, 1, false, high).frame;
        same(small.width, 36);
        same(big.width, 120);
        covers(small, lens, width);
        covers(big, lens, width);
        assert(small.y < big.y);
    }
}

static void test_modes_and_activity(void)
{
    ultra_island_rect stock = {180, 12, 120, 36};
    ultra_island_preferences off = {ULTRA_ISLAND_OFF, -5.5, 0.5, false};
    ultra_island_preferences standard = {ULTRA_ISLAND_STANDARD, -5.5, 0.5, true};
    stock_frame(ultra_island_compute(480, 1040, stock, 0.8, false, standard), stock, 0.8);
    stock_frame(ultra_island_compute(480, 1040, stock, 0.8, false, off), stock, 0);
    stock_frame(ultra_island_compute(480, 1040, stock, 0.8, true, off), stock, 0.8);
    stock_frame(ultra_island_compute(480, 1040, stock, 0.8, true, compact), stock, 0.8);
    ultra_island_preferences keep_compact = compact;
    keep_compact.hide_active = true;
    ultra_island_layout compact_active = ultra_island_compute(480, 1040, stock, 0.8, true, keep_compact);
    same(compact_active.frame.width, 60);
    covers(compact_active.frame, ultra_island_cutout(480, 1040), 480);
    same(compact_active.alpha, 0.8);
    off.hide_active = true;
    stock_frame(ultra_island_compute(480, 1040, stock, 0.8, true, off), stock, 0);
    stock_frame(ultra_island_compute(1040, 480, stock, 0.8, false, off), stock, 0.8);
    stock_frame(ultra_island_compute(393, 852, stock, 0.8, false, off), stock, 0.8);
}

static void test_nonfinite_preferences(void)
{
    ultra_island_rect stock = {180, 12, 120, 36};
    ultra_island_preferences invalid = {ULTRA_ISLAND_PUNCH_DOT, NAN, INFINITY, false};
    ultra_island_layout expected = ultra_island_compute(480, 1040, stock, 1, false, compact);
    stock_frame(ultra_island_compute(480, 1040, stock, 1, false, invalid), expected.frame, 1);
}

static void test_slider_travel_and_curtains(void)
{
    const ultra_island_rect stock = {177, 11, 126, 37};
    const ultra_island_rect other = {177, 13, 126, 37};
    ultra_island_rect lens = ultra_island_cutout(480, 1040);
    ultra_island_preferences prefs = compact;
    for (int tenth = -110; tenth <= -43; ++tenth) {
        prefs.top_offset_pt = tenth / 10.0;
        ultra_island_layout result = ultra_island_compute(480, 1040, stock, 1, false, prefs);
        same(result.frame.y, 11.0 + prefs.top_offset_pt);
        same(result.frame.width, 63);
        covers(result.frame, lens, 480);
        stock_frame(ultra_island_compute(480, 1040, other, 0.6, false, prefs), result.frame, 0.6);
    }
    prefs.top_offset_pt = 8;
    same(ultra_island_compute(480, 1040, stock, 1, false, prefs).frame.y, lens.y);
    ultra_island_rect active = {116, 11, 248, 52};
    stock_frame(ultra_island_compute(480, 1040, active, 1, true, compact), active, 1);
    prefs = compact;
    prefs.hide_active = true;
    stock_frame(ultra_island_compute(480, 1040, active, 1, true, prefs),
        (ultra_island_rect){178, 5.5, 124, 26}, 1);
}

int main(void)
{
    test_models();
    test_default_layout();
    test_tiers_and_clamps();
    test_modes_and_activity();
    test_nonfinite_preferences();
    test_slider_travel_and_curtains();
    puts("ultra-island geometry: 6 tests passed");
    return 0;
}
