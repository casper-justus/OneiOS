/* SPDX-License-Identifier: MIT
 *
 * CoreGPS protobuf wire codec for OneiOS `ikernel-gpsd` (`com.apple.gpsd`).
 *
 * Matches the frozen iOS 27.2.1 (`24B156`, `CoreGPS-367.0.2`) `proto::gpsd::Request`
 * and `proto::gpsd::Indication` wire schemas consumed by `/usr/libexec/locationd`
 * (`CLCoreGPSClient` / `CLGnssDaemonDevice` over `NSXPCConnection("com.apple.gpsd")`).
 */

#ifndef ONEIOS_COREGPS_PROTO_H
#define ONEIOS_COREGPS_PROTO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* 88-byte little-endian binary record streamed by `ikernel` on `/dev/gnss`. */
typedef struct {
    uint32_t flags;
    uint16_t satellites_used;
    uint16_t satellites_in_view;
    double latitude_deg;
    double longitude_deg;
    double altitude_m;
    double speed_mps;
    double bearing_deg;
    double h_accuracy_m;
    double v_accuracy_m;
    double speed_accuracy_mps;
    double bearing_accuracy_deg;
    int64_t timestamp_ms;
} OneiOSGnssFix;

_Static_assert(sizeof(OneiOSGnssFix) == 88, "OneiOSGnssFix ABI must be 88 bytes");

/* `OneiOSGnssFix.flags` bitmask matching `android.hardware.gnss.GnssLocation`. */
#define ONEIOS_GNSS_HAS_LAT_LONG            0x0001u
#define ONEIOS_GNSS_HAS_ALTITUDE            0x0002u
#define ONEIOS_GNSS_HAS_SPEED               0x0004u
#define ONEIOS_GNSS_HAS_BEARING             0x0008u
#define ONEIOS_GNSS_HAS_HORIZONTAL_ACCURACY 0x0010u
#define ONEIOS_GNSS_HAS_VERTICAL_ACCURACY   0x0020u
#define ONEIOS_GNSS_HAS_SPEED_ACCURACY      0x0040u
#define ONEIOS_GNSS_HAS_BEARING_ACCURACY    0x0080u

/* Darwin `_IOR('G', 1, OneiOSGnssFix)` / `_IOW('G', 2, int32_t)` / `_IOR('G', 3, int32_t)` */
#define ONEIOS_GNSS_IOC_GET_FIX      0x40584701UL
#define ONEIOS_GNSS_IOC_SET_INTERVAL 0x80044702UL
#define ONEIOS_GNSS_IOC_GET_STATUS   0x40044703UL

/* `proto::gpsd::Request::Type` (24B156 CoreGPS-367.0.2) */
typedef enum {
    COREGPS_REQ_DEFAULT = 0,
    COREGPS_REQ_START = 1,
    COREGPS_REQ_STOP = 2,
    COREGPS_REQ_RESET = 3,
    COREGPS_REQ_CLEAR = 4,
    COREGPS_REQ_DELETE_GNSS_DATA = 5,
    COREGPS_REQ_SET_PVTM_REPORT = 6,
    COREGPS_REQ_SET_NMEA_HANDLER = 7,
    COREGPS_REQ_PING = 32,
    COREGPS_REQ_BUILD_DEVICE = 34,
    COREGPS_REQ_TERMINATION_IMMINENT = 35,
    COREGPS_REQ_EXIT = 36,
    COREGPS_REQ_START_EMERGENCY_PREEMPTIVE = 51,
    COREGPS_REQ_STOP_EMERGENCY_PREEMPTIVE = 52,
    COREGPS_REQ_START_EMERGENCY_POSITION = 60,
    COREGPS_REQ_STOP_EMERGENCY_POSITION = 61,
} CoreGpsRequestType;

/* `proto::gpsd::Indication::Type` (24B156 CoreGPS-367.0.2) */
typedef enum {
    COREGPS_IND_DEFAULT = 0,
    COREGPS_IND_PVTM = 1,
    COREGPS_IND_STATUS = 2,
    COREGPS_IND_STOP_COMPLETED = 20,
    COREGPS_IND_START_COMPLETED = 22,
} CoreGpsIndicationType;

/* `proto::gnss::Result` (24B156 CoreGPS-367.0.2) */
typedef enum {
    COREGPS_RESULT_SUCCESS = 1,
    COREGPS_RESULT_ABORTED = 2,
    COREGPS_RESULT_UNKNOWN = 3,
    COREGPS_RESULT_IN_USE = 4,
    COREGPS_RESULT_UNAVAILABLE = 5,
    COREGPS_RESULT_INVALID_ARGUMENT = 6,
    COREGPS_RESULT_TIMEOUT = 7,
    COREGPS_RESULT_DROPPED = 8,
    COREGPS_RESULT_COMPLETED_WITH_FAILURE = 9,
} CoreGpsResult;

/* `proto::gnss::Reliability` valid wire values */
#define COREGPS_RELIABILITY_UNKNOWN  1
#define COREGPS_RELIABILITY_VERY_LOW 10
#define COREGPS_RELIABILITY_LOW      25
#define COREGPS_RELIABILITY_MEDIUM   50
#define COREGPS_RELIABILITY_HIGH     75

/* `proto::gnss::Position::source` bitmask & active GNSS content / estimation tech */
#define COREGPS_POSITION_SOURCE_GNSS 1u
#define COREGPS_GNSS_CONTENT_GNSS    2
#define COREGPS_EST_TECH_GNSS        2

/* GPS epoch (1980-01-06T00:00:00Z) in Unix ms and current GPS-UTC leap seconds (18). */
#define COREGPS_EPOCH_UNIX_MS 315964800000LL
#define COREGPS_LEAP_SECONDS  18

typedef struct {
    uint64_t mach_continuous_time_ns;
    uint32_t transaction_id;
    int32_t type;
    bool has_type;
} CoreGpsRequestHeader;

/* Decodes top-level fields (1: mach_continuous_time_ns, 2: transaction_id, 3: type) of `proto::gpsd::Request`. */
bool coregps_decode_request(const uint8_t *data, size_t len, CoreGpsRequestHeader *out);

/* Encodes `proto::gpsd::Indication` with type `START_COMPLETED` (22) and `start_status` (field 22). */
size_t coregps_encode_start_completed(uint8_t *out,
                                      size_t cap,
                                      int32_t req_type,
                                      uint64_t mach_cont_ns,
                                      int32_t result_code);

/* Encodes `proto::gpsd::Indication` with type `STOP_COMPLETED` (20) and `stop_status` (field 20). */
size_t coregps_encode_stop_completed(uint8_t *out,
                                     size_t cap,
                                     int32_t req_type,
                                     uint64_t mach_cont_ns,
                                     int32_t result_code);

/* Encodes `proto::gpsd::Indication` with type `STATUS` (2) and nested `proto::gpsd::Status` (field 9). */
size_t coregps_encode_status_indication(uint8_t *out,
                                        size_t cap,
                                        int32_t req_type,
                                        uint64_t mach_cont_ns,
                                        uint64_t gpsd_uptime_ns,
                                        uint64_t device_uptime_ns,
                                        bool initialized,
                                        bool active);

/* Encodes `proto::gpsd::Indication` with type `PVTM` (1) and nested `proto::gnss::Fix` (field 4).
 * Returns 0 if `fix` does not contain a valid finite WGS-84 position or if `out` is too small. */
size_t coregps_encode_pvtm_indication(uint8_t *out,
                                      size_t cap,
                                      const OneiOSGnssFix *fix,
                                      uint64_t mach_cont_ns,
                                      int64_t fallback_utc_ms);

/* Converts Unix UTC milliseconds to GPS nanoseconds since 1980-01-06T00:00:00Z (with leap seconds). */
uint64_t coregps_unix_ms_to_gps_ns(int64_t unix_ms);

#ifdef __cplusplus
}
#endif

#endif /* ONEIOS_COREGPS_PROTO_H */
