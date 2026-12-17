/* SPDX-License-Identifier: MIT
 *
 * Host C99 unit tests for `userland/ikernel-gpsd/coregps_proto.c`.
 * Build & run: `cc -Wall -Wextra -Werror -std=c99 coregps_proto.c test_coregps_proto.c -lm -o /tmp/test_coregps_proto && /tmp/test_coregps_proto`
 */

#include "coregps_proto.h"

#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

/* ---- Independent Protobuf Wire Decoder for Strict Verification ---- */

static bool read_varint(const uint8_t *buf, size_t len, size_t *pos, uint64_t *out) {
    uint64_t v = 0;
    unsigned shift = 0;
    while (*pos < len && shift < 64) {
        uint8_t b = buf[(*pos)++];
        v |= (uint64_t)(b & 0x7fu) << shift;
        if ((b & 0x80u) == 0) {
            *out = v;
            return true;
        }
        shift += 7;
    }
    return false;
}

static double read_double(const uint8_t *buf, size_t len, size_t *pos) {
    assert(*pos + 8 <= len);
    uint64_t bits = 0;
    for (size_t i = 0; i < 8; i++) {
        bits |= (uint64_t)buf[*pos + i] << (i * 8);
    }
    *pos += 8;
    double d = 0.0;
    memcpy(&d, &bits, sizeof(d));
    return d;
}

static float read_float(const uint8_t *buf, size_t len, size_t *pos) {
    assert(*pos + 4 <= len);
    uint32_t bits = 0;
    for (size_t i = 0; i < 4; i++) {
        bits |= (uint32_t)buf[*pos + i] << (i * 8);
    }
    *pos += 4;
    float f = 0.0f;
    memcpy(&f, &bits, sizeof(f));
    return f;
}

static void test_decode_request_with_unknown_fields(void) {
    /* Request { mach_continuous_time_ns=987654321, transaction_id=42, type=START(1),
     *           unknown_submsg field 28 (StartContext) = { 0x08, 0x01 } } */
    const uint8_t msg[] = {
        0x08, 0xb1, 0xd1, 0xf9, 0xd6, 0x03, /* field 1 varint = 987654321 */
        0x10, 42,                           /* field 2 varint = 42 */
        0x18, COREGPS_REQ_START,            /* field 3 varint = 1 (START) */
        0xe2, 0x01, 0x02, 0x08, 0x01        /* field 28 length-delimited (2 bytes) */
    };
    CoreGpsRequestHeader hdr;
    assert(coregps_decode_request(msg, sizeof(msg), &hdr));
    assert(hdr.has_type);
    assert(hdr.type == COREGPS_REQ_START);
    assert(hdr.transaction_id == 42);
    assert(hdr.mach_continuous_time_ns == 987654321ULL);

    /* Truncated message must fail cleanly */
    assert(!coregps_decode_request(msg, sizeof(msg) - 1, &hdr));
}

static void test_encode_start_stop_status(void) {
    uint8_t buf[128];

    size_t n = coregps_encode_start_completed(buf, sizeof(buf), COREGPS_REQ_START, 5000000000ULL, COREGPS_RESULT_SUCCESS);
    assert(n > 0);
    size_t pos = 0;
    int32_t ind_type = 0, req_type = 0, start_st = 0;
    uint64_t mct = 0;
    while (pos < n) {
        uint64_t tag = 0, val = 0;
        assert(read_varint(buf, n, &pos, &tag));
        assert((tag & 7u) == 0);
        assert(read_varint(buf, n, &pos, &val));
        if ((tag >> 3) == 1) ind_type = (int32_t)val;
        if ((tag >> 3) == 2) req_type = (int32_t)val;
        if ((tag >> 3) == 3) mct = val;
        if ((tag >> 3) == 22) start_st = (int32_t)val;
    }
    assert(ind_type == COREGPS_IND_START_COMPLETED);
    assert(req_type == COREGPS_REQ_START);
    assert(mct == 5000000000ULL);
    assert(start_st == COREGPS_RESULT_SUCCESS);

    size_t ns = coregps_encode_stop_completed(buf, sizeof(buf), COREGPS_REQ_STOP, 6000000000ULL, COREGPS_RESULT_SUCCESS);
    assert(ns > 0);
    pos = 0;
    ind_type = req_type = 0;
    int32_t stop_st = 0;
    while (pos < ns) {
        uint64_t tag = 0, val = 0;
        assert(read_varint(buf, ns, &pos, &tag));
        assert((tag & 7u) == 0);
        assert(read_varint(buf, ns, &pos, &val));
        if ((tag >> 3) == 1) ind_type = (int32_t)val;
        if ((tag >> 3) == 2) req_type = (int32_t)val;
        if ((tag >> 3) == 20) stop_st = (int32_t)val;
    }
    assert(ind_type == COREGPS_IND_STOP_COMPLETED);
    assert(req_type == COREGPS_REQ_STOP);
    assert(stop_st == COREGPS_RESULT_SUCCESS);

    size_t nst = coregps_encode_status_indication(buf, sizeof(buf), COREGPS_REQ_BUILD_DEVICE, 7000000000ULL,
                                                  1000000000ULL, 500000000ULL, true, true);
    assert(nst > 0);
}

static void test_encode_pvtm_fix_satisfies_locationd_invariants(void) {
    OneiOSGnssFix fix = {
        .flags = ONEIOS_GNSS_HAS_LAT_LONG | ONEIOS_GNSS_HAS_ALTITUDE | ONEIOS_GNSS_HAS_SPEED |
                 ONEIOS_GNSS_HAS_BEARING | ONEIOS_GNSS_HAS_HORIZONTAL_ACCURACY | ONEIOS_GNSS_HAS_VERTICAL_ACCURACY |
                 ONEIOS_GNSS_HAS_SPEED_ACCURACY | ONEIOS_GNSS_HAS_BEARING_ACCURACY,
        .satellites_used = 9,
        .satellites_in_view = 15,
        .latitude_deg = 37.7749,
        .longitude_deg = -122.4194,
        .altitude_m = 18.5,
        .speed_mps = 12.3,
        .bearing_deg = 275.5,
        .h_accuracy_m = 4.2,
        .v_accuracy_m = 6.8,
        .speed_accuracy_mps = 0.4,
        .bearing_accuracy_deg = 3.5,
        .timestamp_ms = 1797172245500LL,
    };

    uint8_t buf[512];
    size_t n = coregps_encode_pvtm_indication(buf, sizeof(buf), &fix, 42500000000ULL, 0);
    assert(n > 0);

    /* Walk top-level Indication -> Fix -> {Time, Position, Velocity} and verify every field! */
    size_t pos = 0;
    int32_t ind_type = 0;
    uint64_t mct_ns = 0;
    const uint8_t *fix_ptr = NULL;
    size_t fix_len = 0;

    while (pos < n) {
        uint64_t tag = 0;
        assert(read_varint(buf, n, &pos, &tag));
        uint32_t field = (uint32_t)(tag >> 3);
        uint32_t wire = (uint32_t)(tag & 7u);
        if (field == 1 && wire == 0) {
            uint64_t v = 0;
            assert(read_varint(buf, n, &pos, &v));
            ind_type = (int32_t)v;
        } else if (field == 3 && wire == 0) {
            assert(read_varint(buf, n, &pos, &mct_ns));
        } else if (field == 4 && wire == 2) {
            uint64_t l = 0;
            assert(read_varint(buf, n, &pos, &l));
            assert(pos + l <= n);
            fix_ptr = buf + pos;
            fix_len = (size_t)l;
            pos += (size_t)l;
        } else {
            assert(0 && "unexpected top-level Indication field");
        }
    }
    assert(ind_type == COREGPS_IND_PVTM);
    assert(mct_ns == 42500000000ULL);
    assert(fix_ptr != NULL && fix_len > 0);

    /* Decode Fix */
    size_t fpos = 0;
    const uint8_t *time_ptr = NULL, *pos_ptr = NULL, *vel_ptr = NULL;
    size_t time_len = 0, pos_len = 0, vel_len = 0;
    int32_t est_tech = 0;
    while (fpos < fix_len) {
        uint64_t tag = 0;
        assert(read_varint(fix_ptr, fix_len, &fpos, &tag));
        uint32_t field = (uint32_t)(tag >> 3);
        uint32_t wire = (uint32_t)(tag & 7u);
        if (wire == 2) {
            uint64_t l = 0;
            assert(read_varint(fix_ptr, fix_len, &fpos, &l));
            assert(fpos + l <= fix_len);
            if (field == 1) { time_ptr = fix_ptr + fpos; time_len = (size_t)l; }
            else if (field == 2) { pos_ptr = fix_ptr + fpos; pos_len = (size_t)l; }
            else if (field == 3) { vel_ptr = fix_ptr + fpos; vel_len = (size_t)l; }
            fpos += (size_t)l;
        } else if (wire == 0) {
            uint64_t v = 0;
            assert(read_varint(fix_ptr, fix_len, &fpos, &v));
            if (field == 5) est_tech = (int32_t)v;
        }
    }
    assert(time_ptr && pos_ptr && vel_ptr);
    assert(est_tech == COREGPS_EST_TECH_GNSS);

    /* Verify Time */
    size_t tp = 0;
    uint64_t gps_ns = 0;
    float gps_unc = 0.0f;
    int32_t leap = 0;
    double mach_s = 0.0;
    while (tp < time_len) {
        uint64_t tag = 0;
        assert(read_varint(time_ptr, time_len, &tp, &tag));
        uint32_t f = (uint32_t)(tag >> 3), w = (uint32_t)(tag & 7u);
        if (w == 0) {
            uint64_t v = 0;
            assert(read_varint(time_ptr, time_len, &tp, &v));
            if (f == 1) gps_ns = v;
            if (f == 4) leap = (int32_t)v;
        } else if (w == 5) {
            float fv = read_float(time_ptr, time_len, &tp);
            if (f == 2) gps_unc = fv;
        } else if (w == 1) {
            double dv = read_double(time_ptr, time_len, &tp);
            if (f == 6) mach_s = dv;
        }
    }
    assert(gps_ns == coregps_unix_ms_to_gps_ns(1797172245500LL));
    assert(gps_unc > 0.0f);
    assert(leap == COREGPS_LEAP_SECONDS);
    assert(fabs(mach_s - 42.5) < 1e-6);

    /* Verify Position */
    size_t pp = 0;
    double lat = 0, lon = 0, alt = 0, vunc = 0, smaj = 0, smin = 0;
    int32_t rel = 0, content = 0;
    uint32_t src = 0;
    while (pp < pos_len) {
        uint64_t tag = 0;
        assert(read_varint(pos_ptr, pos_len, &pp, &tag));
        uint32_t f = (uint32_t)(tag >> 3), w = (uint32_t)(tag & 7u);
        if (w == 1) {
            double dv = read_double(pos_ptr, pos_len, &pp);
            if (f == 1) lat = dv;
            else if (f == 2) lon = dv;
            else if (f == 3) alt = dv;
            else if (f == 5) vunc = dv;
            else if (f == 6) smaj = dv;
            else if (f == 7) smin = dv;
        } else if (w == 0) {
            uint64_t v = 0;
            assert(read_varint(pos_ptr, pos_len, &pp, &v));
            if (f == 9) src = (uint32_t)v;
            else if (f == 10) rel = (int32_t)v;
            else if (f == 12) content = (int32_t)v;
        }
    }
    assert(fabs(lat - 37.7749) < 1e-9);
    assert(fabs(lon - (-122.4194)) < 1e-9);
    assert(fabs(alt - 18.5) < 1e-9);
    assert(vunc > 0.0 && fabs(vunc - 6.8) < 1e-9);
    assert(smaj > 0.0 && fabs(smaj - 4.2) < 1e-9);
    assert(smin > 0.0 && fabs(smin - 4.2) < 1e-9);
    assert(src == COREGPS_POSITION_SOURCE_GNSS);
    assert(rel == COREGPS_RELIABILITY_HIGH);
    assert(content == COREGPS_GNSS_CONTENT_GNSS);

    /* Verify Velocity */
    size_t vp = 0;
    double spd = -1.0, spd_unc = 0.0, crs = -1.0, crs_unc = 0.0;
    while (vp < vel_len) {
        uint64_t tag = 0;
        assert(read_varint(vel_ptr, vel_len, &vp, &tag));
        uint32_t f = (uint32_t)(tag >> 3), w = (uint32_t)(tag & 7u);
        assert(w == 1);
        double dv = read_double(vel_ptr, vel_len, &vp);
        if (f == 1) spd = dv;
        else if (f == 2) spd_unc = dv;
        else if (f == 5) crs = dv;
        else if (f == 6) crs_unc = dv;
    }
    assert(fabs(spd - 12.3) < 1e-9);
    assert(fabs(spd_unc - 0.4) < 1e-9);
    assert(fabs(crs - 275.5) < 1e-9);
    assert(fabs(crs_unc - 3.5) < 1e-9);
}

static void test_edge_cases_and_invalid_fixes(void) {
    uint8_t buf[512];

    /* Missing HAS_LAT_LONG must return 0 */
    OneiOSGnssFix bad = {.flags = 0, .latitude_deg = 37.0, .longitude_deg = -122.0};
    assert(coregps_encode_pvtm_indication(buf, sizeof(buf), &bad, 1000, 1797172245500LL) == 0);

    /* NaN or out-of-range coordinates must return 0 */
    OneiOSGnssFix oob = {.flags = ONEIOS_GNSS_HAS_LAT_LONG, .latitude_deg = 95.0, .longitude_deg = 0.0};
    assert(coregps_encode_pvtm_indication(buf, sizeof(buf), &oob, 1000, 1797172245500LL) == 0);

    /* Minimal valid fix (no altitude, no speed, no bearing, lon == -180.0, timestamp == 0) must still encode validly */
    OneiOSGnssFix minimal = {
        .flags = ONEIOS_GNSS_HAS_LAT_LONG,
        .latitude_deg = 0.0,
        .longitude_deg = -180.0,
        .timestamp_ms = 0,
    };
    size_t n = coregps_encode_pvtm_indication(buf, sizeof(buf), &minimal, 0, 1797172245500LL);
    assert(n > 0);
}

int main(void) {
    test_decode_request_with_unknown_fields();
    test_encode_start_stop_status();
    test_encode_pvtm_fix_satisfies_locationd_invariants();
    test_edge_cases_and_invalid_fixes();
    printf("PASS: test_coregps_proto (4/4 tests passed)\n");
    return 0;
}
