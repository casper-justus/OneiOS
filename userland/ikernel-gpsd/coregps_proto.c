/* SPDX-License-Identifier: MIT
 *
 * Pure C99 protobuf wire encoder/decoder for OneiOS `ikernel-gpsd` (`com.apple.gpsd`).
 * Zero external dependencies; compiled both into `arm64e` iOS 27 `ikernel-gpsd` and host unit tests.
 */

#include "coregps_proto.h"

#include <math.h>
#include <string.h>

/* ---- Minimal Protobuf Wire Writer ---- */

typedef struct {
    uint8_t *buf;
    size_t cap;
    size_t len;
    bool overflow;
} PbWriter;

static void pb_init(PbWriter *w, uint8_t *buf, size_t cap) {
    w->buf = buf;
    w->cap = cap;
    w->len = 0;
    w->overflow = false;
}

static void pb_put_byte(PbWriter *w, uint8_t b) {
    if (w->overflow || w->len >= w->cap) {
        w->overflow = true;
        return;
    }
    w->buf[w->len++] = b;
}

static void pb_put_bytes(PbWriter *w, const uint8_t *src, size_t n) {
    if (w->overflow || n > w->cap - w->len) {
        w->overflow = true;
        return;
    }
    if (n > 0) {
        memcpy(w->buf + w->len, src, n);
        w->len += n;
    }
}

static void pb_put_varint(PbWriter *w, uint64_t v) {
    while (v >= 0x80u) {
        pb_put_byte(w, (uint8_t)((v & 0x7fu) | 0x80u));
        v >>= 7;
    }
    pb_put_byte(w, (uint8_t)v);
}

static void pb_put_tag(PbWriter *w, uint32_t field, uint32_t wire_type) {
    pb_put_varint(w, ((uint64_t)field << 3) | (uint64_t)(wire_type & 7u));
}

static void pb_put_uint64(PbWriter *w, uint32_t field, uint64_t v) {
    pb_put_tag(w, field, 0);
    pb_put_varint(w, v);
}

static void pb_put_uint32(PbWriter *w, uint32_t field, uint32_t v) {
    pb_put_tag(w, field, 0);
    pb_put_varint(w, (uint64_t)v);
}

static void pb_put_int32(PbWriter *w, uint32_t field, int32_t v) {
    pb_put_tag(w, field, 0);
    pb_put_varint(w, (uint64_t)(int64_t)v);
}

static void pb_put_bool(PbWriter *w, uint32_t field, bool v) {
    pb_put_tag(w, field, 0);
    pb_put_byte(w, v ? 1u : 0u);
}

static void pb_put_double(PbWriter *w, uint32_t field, double v) {
    uint64_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    uint8_t le[8];
    for (size_t i = 0; i < 8; i++) {
        le[i] = (uint8_t)((bits >> (i * 8)) & 0xffu);
    }
    pb_put_tag(w, field, 1);
    pb_put_bytes(w, le, sizeof(le));
}

static void pb_put_float(PbWriter *w, uint32_t field, float v) {
    uint32_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    uint8_t le[4];
    for (size_t i = 0; i < 4; i++) {
        le[i] = (uint8_t)((bits >> (i * 8)) & 0xffu);
    }
    pb_put_tag(w, field, 5);
    pb_put_bytes(w, le, sizeof(le));
}

static void pb_put_submsg(PbWriter *w, uint32_t field, const uint8_t *msg, size_t len) {
    pb_put_tag(w, field, 2);
    pb_put_varint(w, (uint64_t)len);
    pb_put_bytes(w, msg, len);
}

/* ---- Minimal Protobuf Wire Reader ---- */

static bool pb_read_varint(const uint8_t *data, size_t len, size_t *pos, uint64_t *out) {
    uint64_t result = 0;
    unsigned shift = 0;
    while (*pos < len && shift < 64) {
        uint8_t b = data[(*pos)++];
        result |= (uint64_t)(b & 0x7fu) << shift;
        if ((b & 0x80u) == 0) {
            *out = result;
            return true;
        }
        shift += 7;
    }
    return false;
}

static bool pb_skip_field(const uint8_t *data, size_t len, size_t *pos, uint32_t wire_type) {
    uint64_t tmp = 0;
    switch (wire_type) {
        case 0: /* varint */
            return pb_read_varint(data, len, pos, &tmp);
        case 1: /* 64-bit */
            if (*pos + 8 > len) return false;
            *pos += 8;
            return true;
        case 2: /* length-delimited */
            if (!pb_read_varint(data, len, pos, &tmp)) return false;
            if (tmp > len - *pos) return false;
            *pos += (size_t)tmp;
            return true;
        case 5: /* 32-bit */
            if (*pos + 4 > len) return false;
            *pos += 4;
            return true;
        default:
            return false;
    }
}

/* ---- Public CoreGPS Request Decoder ---- */

bool coregps_decode_request(const uint8_t *data, size_t len, CoreGpsRequestHeader *out) {
    if (!out) return false;
    memset(out, 0, sizeof(*out));
    if (!data && len > 0) return false;

    size_t pos = 0;
    while (pos < len) {
        uint64_t tag = 0;
        if (!pb_read_varint(data, len, &pos, &tag)) {
            return false;
        }
        uint32_t field = (uint32_t)(tag >> 3);
        uint32_t wire = (uint32_t)(tag & 7u);
        if (field == 0) return false;

        if (field == 1 && wire == 0) {
            if (!pb_read_varint(data, len, &pos, &out->mach_continuous_time_ns)) return false;
        } else if (field == 2 && wire == 0) {
            uint64_t v = 0;
            if (!pb_read_varint(data, len, &pos, &v)) return false;
            out->transaction_id = (uint32_t)v;
        } else if (field == 3 && wire == 0) {
            uint64_t v = 0;
            if (!pb_read_varint(data, len, &pos, &v)) return false;
            out->type = (int32_t)v;
            out->has_type = true;
        } else {
            if (!pb_skip_field(data, len, &pos, wire)) return false;
        }
    }
    return true;
}

/* ---- Public CoreGPS Indication Encoders ---- */

uint64_t coregps_unix_ms_to_gps_ns(int64_t unix_ms) {
    if (unix_ms <= COREGPS_EPOCH_UNIX_MS) {
        return (uint64_t)COREGPS_LEAP_SECONDS * 1000000000ULL;
    }
    uint64_t delta_ms = (uint64_t)(unix_ms - COREGPS_EPOCH_UNIX_MS);
    return delta_ms * 1000000ULL + (uint64_t)COREGPS_LEAP_SECONDS * 1000000000ULL;
}

size_t coregps_encode_start_completed(uint8_t *out,
                                      size_t cap,
                                      int32_t req_type,
                                      uint64_t mach_cont_ns,
                                      int32_t result_code) {
    PbWriter w;
    pb_init(&w, out, cap);
    pb_put_int32(&w, 1, COREGPS_IND_START_COMPLETED); /* type */
    if (req_type > 0) {
        pb_put_int32(&w, 2, req_type); /* request_type */
    }
    pb_put_uint64(&w, 3, mach_cont_ns); /* mach_continuous_time_ns */
    pb_put_int32(&w, 22, result_code);  /* start_status */
    return w.overflow ? 0 : w.len;
}

size_t coregps_encode_stop_completed(uint8_t *out,
                                     size_t cap,
                                     int32_t req_type,
                                     uint64_t mach_cont_ns,
                                     int32_t result_code) {
    PbWriter w;
    pb_init(&w, out, cap);
    pb_put_int32(&w, 1, COREGPS_IND_STOP_COMPLETED); /* type */
    if (req_type > 0) {
        pb_put_int32(&w, 2, req_type); /* request_type */
    }
    pb_put_uint64(&w, 3, mach_cont_ns); /* mach_continuous_time_ns */
    pb_put_int32(&w, 20, result_code);  /* stop_status */
    return w.overflow ? 0 : w.len;
}

size_t coregps_encode_status_indication(uint8_t *out,
                                        size_t cap,
                                        int32_t req_type,
                                        uint64_t mach_cont_ns,
                                        uint64_t gpsd_uptime_ns,
                                        uint64_t device_uptime_ns,
                                        bool initialized,
                                        bool active) {
    uint8_t st_buf[64];
    PbWriter st;
    pb_init(&st, st_buf, sizeof(st_buf));
    pb_put_uint64(&st, 1, gpsd_uptime_ns);   /* gpsd_uptime */
    pb_put_uint64(&st, 2, device_uptime_ns); /* device_uptime */
    pb_put_bool(&st, 3, initialized);        /* is_device_initialized */
    pb_put_bool(&st, 4, false);              /* is_device_interface_busy */
    pb_put_bool(&st, 5, active);             /* is_device_active */
    if (st.overflow) return 0;

    PbWriter w;
    pb_init(&w, out, cap);
    pb_put_int32(&w, 1, COREGPS_IND_STATUS); /* type */
    if (req_type > 0) {
        pb_put_int32(&w, 2, req_type); /* request_type */
    }
    pb_put_uint64(&w, 3, mach_cont_ns);        /* mach_continuous_time_ns */
    pb_put_submsg(&w, 9, st_buf, st.len);      /* status */
    return w.overflow ? 0 : w.len;
}

size_t coregps_encode_pvtm_indication(uint8_t *out,
                                      size_t cap,
                                      const OneiOSGnssFix *fix,
                                      uint64_t mach_cont_ns,
                                      int64_t fallback_utc_ms) {
    if (!fix || !out) return 0;
    if ((fix->flags & ONEIOS_GNSS_HAS_LAT_LONG) == 0) return 0;
    if (!isfinite(fix->latitude_deg) || !isfinite(fix->longitude_deg)) return 0;
    if (fix->latitude_deg < -90.0 || fix->latitude_deg > 90.0) return 0;
    if (fix->longitude_deg < -180.0 || fix->longitude_deg > 180.0) return 0;

    /* Enforce gnss::Position::isValid(): -180.0 < lon <= 180.0 */
    double lon = fix->longitude_deg;
    if (lon == -180.0) {
        lon = 180.0;
    }

    double alt = 0.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_ALTITUDE) != 0 && isfinite(fix->altitude_m) && fix->altitude_m >= -1000.0) {
        alt = fix->altitude_m;
    }

    double h_acc = 10.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_HORIZONTAL_ACCURACY) != 0 && isfinite(fix->h_accuracy_m) &&
        fix->h_accuracy_m > 0.0) {
        h_acc = fix->h_accuracy_m;
    }

    double v_acc = (h_acc * 1.5 > 10.0) ? (h_acc * 1.5) : 10.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_VERTICAL_ACCURACY) != 0 && isfinite(fix->v_accuracy_m) &&
        fix->v_accuracy_m > 0.0) {
        v_acc = fix->v_accuracy_m;
    }

    int32_t reliability = COREGPS_RELIABILITY_LOW;
    if (h_acc <= 25.0) {
        reliability = COREGPS_RELIABILITY_HIGH;
    } else if (h_acc <= 100.0) {
        reliability = COREGPS_RELIABILITY_MEDIUM;
    }

    int64_t utc_ms = (fix->timestamp_ms > COREGPS_EPOCH_UNIX_MS) ? fix->timestamp_ms : fallback_utc_ms;
    uint64_t gps_ns = coregps_unix_ms_to_gps_ns(utc_ms);
    double mach_sec = (double)mach_cont_ns / 1e9;
    if (mach_sec <= 0.0) {
        mach_sec = 0.001;
    }

    /* 1. Encode proto::gnss::Time */
    uint8_t time_buf[128];
    PbWriter tw;
    pb_init(&tw, time_buf, sizeof(time_buf));
    pb_put_uint64(&tw, 1, gps_ns);                   /* gps_nano_seconds */
    pb_put_float(&tw, 2, 10000000.0f);               /* gps_time_uncertainty_nano_seconds (10 ms) */
    pb_put_bool(&tw, 3, true);                       /* leap_seconds_from_gps_start_valid */
    pb_put_int32(&tw, 4, COREGPS_LEAP_SECONDS);      /* leap_seconds_from_gps_start */
    pb_put_uint64(&tw, 5, gps_ns);                   /* clock_nano_seconds */
    pb_put_double(&tw, 6, mach_sec);                 /* mach_continuous_seconds */
    pb_put_double(&tw, 7, 0.01);                     /* mach_continuous_uncertainty_seconds (10 ms) */
    if (tw.overflow) return 0;

    /* 2. Encode proto::gnss::Position (satisfies gnss::Position::isValid()) */
    uint8_t pos_buf[160];
    PbWriter pw;
    pb_init(&pw, pos_buf, sizeof(pos_buf));
    pb_put_double(&pw, 1, fix->latitude_deg);        /* latitude */
    pb_put_double(&pw, 2, lon);                      /* longitude */
    pb_put_double(&pw, 3, alt);                      /* alt_wgs84 */
    pb_put_double(&pw, 4, 0.0);                      /* undulation */
    pb_put_double(&pw, 5, v_acc);                    /* vertical_uncertainty (> 0) */
    pb_put_double(&pw, 6, h_acc);                    /* semi_major_horizontal_uncertainty (> 0) */
    pb_put_double(&pw, 7, h_acc);                    /* semi_minor_horizontal_uncertainty (> 0) */
    pb_put_double(&pw, 8, 0.0);                      /* semi_major_azimuth_horizontal_uncertainty [0, 180) */
    pb_put_uint32(&pw, 9, COREGPS_POSITION_SOURCE_GNSS); /* source */
    pb_put_int32(&pw, 10, reliability);              /* reliability */
    pb_put_uint64(&pw, 11, 0);                       /* assistance_used */
    pb_put_int32(&pw, 12, COREGPS_GNSS_CONTENT_GNSS); /* gnss_content_in_fix */
    if (pw.overflow) return 0;

    /* 3. Encode proto::gnss::Velocity (satisfies gnss::Velocity::isValid()) */
    uint8_t vel_buf[96];
    PbWriter vw;
    pb_init(&vw, vel_buf, sizeof(vel_buf));
    double speed = 0.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_SPEED) != 0 && isfinite(fix->speed_mps) && fix->speed_mps >= 0.0) {
        speed = fix->speed_mps;
    }
    double speed_unc = 1.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_SPEED_ACCURACY) != 0 && isfinite(fix->speed_accuracy_mps) &&
        fix->speed_accuracy_mps > 0.0) {
        speed_unc = fix->speed_accuracy_mps;
    }
    double course = -1.0;
    double course_unc = -1.0;
    if ((fix->flags & ONEIOS_GNSS_HAS_BEARING) != 0 && isfinite(fix->bearing_deg)) {
        course = fmod(fix->bearing_deg, 360.0);
        if (course < 0.0) course += 360.0;
        if (course >= 360.0) course = 0.0;
        course_unc = 15.0;
        if ((fix->flags & ONEIOS_GNSS_HAS_BEARING_ACCURACY) != 0 && isfinite(fix->bearing_accuracy_deg) &&
            fix->bearing_accuracy_deg > 0.0) {
            course_unc = fix->bearing_accuracy_deg;
        }
    }
    pb_put_double(&vw, 1, speed);      /* horiz_speed (>= 0) */
    pb_put_double(&vw, 2, speed_unc);  /* horiz_speed_unc (> 0) */
    pb_put_double(&vw, 3, 0.0);        /* vert_velocity */
    pb_put_double(&vw, 4, 2.0);        /* vert_velocity_unc (> 0) */
    pb_put_double(&vw, 5, course);     /* course (-1 or [0, 360)) */
    pb_put_double(&vw, 6, course_unc); /* course_unc (> 0 when course valid) */
    if (vw.overflow) return 0;

    /* 4. Encode proto::gnss::Fix */
    uint8_t fix_buf[448];
    PbWriter fw;
    pb_init(&fw, fix_buf, sizeof(fix_buf));
    pb_put_submsg(&fw, 1, time_buf, tw.len);         /* time */
    pb_put_submsg(&fw, 2, pos_buf, pw.len);          /* position */
    pb_put_submsg(&fw, 3, vel_buf, vw.len);          /* velocity */
    pb_put_uint64(&fw, 4, 0);                        /* spoofing_flags */
    pb_put_int32(&fw, 5, COREGPS_EST_TECH_GNSS);     /* estimation_technology */
    if (fw.overflow) return 0;

    /* 5. Encode top-level proto::gpsd::Indication (type = PVTM = 1) */
    PbWriter w;
    pb_init(&w, out, cap);
    pb_put_int32(&w, 1, COREGPS_IND_PVTM);           /* type */
    pb_put_uint64(&w, 3, mach_cont_ns);              /* mach_continuous_time_ns */
    pb_put_submsg(&w, 4, fix_buf, fw.len);           /* fix */
    return w.overflow ? 0 : w.len;
}
