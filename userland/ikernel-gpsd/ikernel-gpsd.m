/* SPDX-License-Identifier: MIT
 *
 * OneiOS `ikernel-gpsd`: real Android GNSS -> iOS `locationd` CoreGPS XPC daemon.
 *
 * Implements Mach service `com.apple.gpsd` (`NSXPCListener` + `@protocol GPSXPCProtocol`)
 * consumed by stock iOS 27.2.1 (`24B156`) `/usr/libexec/locationd` (`CLGnssProvider` ->
 * `CLCoreGPSClient` -> `CoreGPS.framework`).
 *
 * On-demand battery-saving & One UI-safe lifecycle:
 * - Starts idle when `locationd` connects (does NOT open `/dev/gnss` yet).
 * - Opens `/dev/gnss` lazily on `proto::gpsd::Request::START`, which triggers `xnuhost`'s
 *   `gnss_link.rs` to start Android's `android.hardware.gnss.IGnss/default` v3 HAL.
 * - Streams every 88-byte `OneiOSGnssFix` from `/dev/gnss` (event-driven via GCD
 *   `DISPATCH_SOURCE_TYPE_READ`, zero polling / zero sleep) as a `proto::gpsd::Indication`
 *   (`PVTM` + `Fix { Time, Position, Velocity }`) over `NSXPCConnection` to `locationd`.
 * - Closes `/dev/gnss` immediately on `Request::STOP`, last client disconnect, or
 *   `SIGTERM`/`SIGINT` so `xnuhost` calls `IGnss::stop()` + `close()` and One UI regains GPS.
 */

#import <Foundation/Foundation.h>
#import <objc/message.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/time.h>
#include <unistd.h>

#include "coregps_proto.h"

#define GNSS_DEV_PATH "/dev/gnss"

/* Matches `GPSXPC.GPSXPCProtocol` (`_TtP6GPSXPC14GPSXPCProtocol_`): single `onData:` selector. */
@protocol GPSXPCProtocol
- (void)onData:(NSData *)data;
@end

static uint64_t now_mach_continuous_ns(void) {
    static mach_timebase_info_data_t tb = {0, 0};
    if (tb.denom == 0) {
        mach_timebase_info(&tb);
        if (tb.denom == 0) {
            tb.numer = 1;
            tb.denom = 1;
        }
    }
    uint64_t ticks = mach_continuous_time();
    return (ticks / tb.denom) * tb.numer + ((ticks % tb.denom) * tb.numer) / tb.denom;
}

static int64_t now_utc_ms(void) {
    struct timeval tv;
    if (gettimeofday(&tv, NULL) == 0) {
        return (int64_t)tv.tv_sec * 1000LL + (int64_t)(tv.tv_usec / 1000);
    }
    return 0;
}

@interface OneiOSGpsdService : NSObject <NSXPCListenerDelegate, GPSXPCProtocol>
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, strong) NSMutableArray<NSXPCConnection *> *clients;
@property (nonatomic, strong) dispatch_source_t gnssSource;
@property (nonatomic, assign) int gnssFd;
@property (nonatomic, assign) bool gnssActive;
@property (nonatomic, assign) uint64_t bootTimeNs;
@property (nonatomic, assign) uint64_t deviceStartNs;
@property (nonatomic, assign) uint64_t fixesSent;
@end

@implementation OneiOSGpsdService {
    uint8_t _rxBuf[sizeof(OneiOSGnssFix)];
    size_t _rxLen;
}

- (instancetype)initWithQueue:(dispatch_queue_t)queue {
    self = [super init];
    if (self) {
        _queue = queue;
        _clients = [NSMutableArray array];
        _gnssFd = -1;
        _gnssActive = false;
        _bootTimeNs = now_mach_continuous_ns();
        _deviceStartNs = _bootTimeNs;
        _fixesSent = 0;
        _rxLen = 0;
    }
    return self;
}

- (void)dealloc {
    [self stopGnssStream];
}

- (void)broadcastIndication:(const uint8_t *)bytes length:(size_t)len {
    if (!bytes || len == 0 || self.clients.count == 0) {
        return;
    }
    NSData *payload = [NSData dataWithBytes:bytes length:len];
    NSArray<NSXPCConnection *> *snapshot = [self.clients copy];
    for (NSXPCConnection *conn in snapshot) {
        id<GPSXPCProtocol> proxy = [conn remoteObjectProxyWithErrorHandler:^(NSError *err) {
            fprintf(stderr, "ikernel-gpsd: remote onData error pid=%d: %s\n",
                    conn.processIdentifier, err.localizedDescription.UTF8String);
        }];
        [proxy onData:payload];
    }
}

- (void)sendStatusForRequest:(int32_t)reqType {
    uint64_t nowNs = now_mach_continuous_ns();
    uint64_t gpsdUp = (nowNs >= self.bootTimeNs) ? (nowNs - self.bootTimeNs) : 0;
    uint64_t devUp = (self.gnssActive && nowNs >= self.deviceStartNs) ? (nowNs - self.deviceStartNs) : 0;
    uint8_t buf[128];
    size_t n = coregps_encode_status_indication(buf, sizeof(buf), reqType, nowNs, gpsdUp, devUp, true, self.gnssActive);
    if (n > 0) {
        [self broadcastIndication:buf length:n];
    }
}

- (void)emitFix:(const OneiOSGnssFix *)fix {
    uint8_t buf[512];
    uint64_t nowNs = now_mach_continuous_ns();
    size_t n = coregps_encode_pvtm_indication(buf, sizeof(buf), fix, nowNs, now_utc_ms());
    if (n == 0) {
        return;
    }
    self.fixesSent++;
    if (self.fixesSent == 1) {
        fprintf(stderr,
                "ikernel-gpsd: first PVTM fix sent to locationd (h_acc=%.1fm v_acc=%.1fm sats=%u/%u bytes=%zu)\n",
                fix->h_accuracy_m, fix->v_accuracy_m, fix->satellites_used, fix->satellites_in_view, n);
    }
    [self broadcastIndication:buf length:n];
}

- (bool)startGnssStream {
    if (self.gnssActive && self.gnssFd >= 0) {
        return true;
    }
    int fd = open(GNSS_DEV_PATH, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        fprintf(stderr, "ikernel-gpsd: open(%s) failed: %s\n", GNSS_DEV_PATH, strerror(errno));
        return false;
    }
    self.gnssFd = fd;
    self.gnssActive = true;
    self.deviceStartNs = now_mach_continuous_ns();
    _rxLen = 0;

    fprintf(stderr, "ikernel-gpsd: GNSS started on demand (fd=%d, clients=%lu)\n",
            fd, (unsigned long)self.clients.count);

    /* If ikernel already cached a fresh fix, push it immediately. */
    OneiOSGnssFix cached;
    memset(&cached, 0, sizeof(cached));
    if (ioctl(fd, ONEIOS_GNSS_IOC_GET_FIX, &cached) == 0 && (cached.flags & ONEIOS_GNSS_HAS_LAT_LONG) != 0) {
        [self emitFix:&cached];
    }

    dispatch_source_t src = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, (uintptr_t)fd, 0, self.queue);
    __weak OneiOSGpsdService *weakSelf = self;
    dispatch_source_set_event_handler(src, ^{
        OneiOSGpsdService *strongSelf = weakSelf;
        if (!strongSelf || strongSelf.gnssFd < 0) return;

        for (;;) {
            ssize_t r = read(strongSelf.gnssFd, strongSelf->_rxBuf + strongSelf->_rxLen,
                             sizeof(OneiOSGnssFix) - strongSelf->_rxLen);
            if (r > 0) {
                strongSelf->_rxLen += (size_t)r;
                if (strongSelf->_rxLen == sizeof(OneiOSGnssFix)) {
                    OneiOSGnssFix fix;
                    memcpy(&fix, strongSelf->_rxBuf, sizeof(fix));
                    strongSelf->_rxLen = 0;
                    [strongSelf emitFix:&fix];
                }
                continue;
            }
            if (r == 0) {
                fprintf(stderr, "ikernel-gpsd: /dev/gnss EOF; stopping stream\n");
                [strongSelf stopGnssStream];
                break;
            }
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            fprintf(stderr, "ikernel-gpsd: /dev/gnss read error: %s\n", strerror(errno));
            [strongSelf stopGnssStream];
            break;
        }
    });
    int closeFd = fd;
    dispatch_source_set_cancel_handler(src, ^{
        close(closeFd);
    });
    self.gnssSource = src;
    dispatch_resume(src);
    return true;
}

- (void)stopGnssStream {
    bool wasActive = self.gnssActive;
    self.gnssActive = false;
    _rxLen = 0;
    if (self.gnssSource) {
        dispatch_source_t src = self.gnssSource;
        self.gnssSource = nil;
        self.gnssFd = -1;
        dispatch_source_cancel(src);
    } else if (self.gnssFd >= 0) {
        close(self.gnssFd);
        self.gnssFd = -1;
    }
    if (wasActive) {
        fprintf(stderr, "ikernel-gpsd: GNSS stopped and /dev/gnss closed (fixes=%llu)\n",
                (unsigned long long)self.fixesSent);
    }
}

/* ---- GPSXPCProtocol (client -> daemon) ---- */

- (void)handleRequestData:(NSData *)data {
    if (!data || data.length == 0) {
        return;
    }
    CoreGpsRequestHeader req;
    if (!coregps_decode_request((const uint8_t *)data.bytes, data.length, &req) || !req.has_type) {
        fprintf(stderr, "ikernel-gpsd: ignored undecodable Request (%lu bytes)\n",
                (unsigned long)data.length);
        return;
    }

    uint64_t nowNs = now_mach_continuous_ns();
    uint8_t reply[128];

    switch (req.type) {
        case COREGPS_REQ_START:
        case COREGPS_REQ_START_EMERGENCY_PREEMPTIVE:
        case COREGPS_REQ_START_EMERGENCY_POSITION: {
            bool ok = [self startGnssStream];
            int32_t rc = ok ? COREGPS_RESULT_SUCCESS : COREGPS_RESULT_UNAVAILABLE;
            size_t n = coregps_encode_start_completed(reply, sizeof(reply), req.type, nowNs, rc);
            if (n > 0) {
                [self broadcastIndication:reply length:n];
            }
            [self sendStatusForRequest:req.type];
            break;
        }
        case COREGPS_REQ_STOP:
        case COREGPS_REQ_STOP_EMERGENCY_PREEMPTIVE:
        case COREGPS_REQ_STOP_EMERGENCY_POSITION:
        case COREGPS_REQ_RESET:
        case COREGPS_REQ_TERMINATION_IMMINENT:
        case COREGPS_REQ_EXIT: {
            [self stopGnssStream];
            size_t n = coregps_encode_stop_completed(reply, sizeof(reply), req.type, nowNs, COREGPS_RESULT_SUCCESS);
            if (n > 0) {
                [self broadcastIndication:reply length:n];
            }
            [self sendStatusForRequest:req.type];
            break;
        }
        case COREGPS_REQ_PING:
        case COREGPS_REQ_BUILD_DEVICE:
        case COREGPS_REQ_SET_PVTM_REPORT:
        case COREGPS_REQ_SET_NMEA_HANDLER:
            [self sendStatusForRequest:req.type];
            break;
        default:
            /* Assistance / config requests: acknowledge cleanly without powering on GNSS prematurely. */
            break;
    }
}

- (void)onData:(NSData *)data {
    NSData *copy = [data copy];
    dispatch_async(self.queue, ^{
        [self handleRequestData:copy];
    });
}

/* ---- NSXPCListenerDelegate ---- */

- (BOOL)listener:(NSXPCListener *)listener shouldAcceptNewConnection:(NSXPCConnection *)conn {
    (void)listener;
    NSXPCInterface *iface = [NSXPCInterface interfaceWithProtocol:@protocol(GPSXPCProtocol)];
    conn.exportedInterface = iface;
    conn.exportedObject = self;
    conn.remoteObjectInterface = iface;

    __weak OneiOSGpsdService *weakSelf = self;
    __weak NSXPCConnection *weakConn = conn;
    void (^onDisconnect)(void) = ^{
        OneiOSGpsdService *strongSelf = weakSelf;
        if (!strongSelf) return;
        dispatch_async(strongSelf.queue, ^{
            NSXPCConnection *strongConn = weakConn;
            if (strongConn) {
                [strongSelf.clients removeObjectIdenticalTo:strongConn];
            }
            fprintf(stderr, "ikernel-gpsd: client disconnected (remaining=%lu)\n",
                    (unsigned long)strongSelf.clients.count);
            if (strongSelf.clients.count == 0) {
                [strongSelf stopGnssStream];
            }
        });
    };
    conn.interruptionHandler = onDisconnect;
    conn.invalidationHandler = onDisconnect;

    [conn resume];
    dispatch_async(self.queue, ^{
        [self.clients addObject:conn];
        fprintf(stderr, "ikernel-gpsd: accepted locationd/CoreGPS client pid=%d (clients=%lu)\n",
                conn.processIdentifier, (unsigned long)self.clients.count);
        /* Announce device initialized & ready (idle until Request::START). */
        [self sendStatusForRequest:COREGPS_REQ_BUILD_DEVICE];
    });
    return YES;
}

@end

int main(int argc, const char *argv[]) {
    (void)argc;
    (void)argv;
    @autoreleasepool {
        dispatch_queue_t queue = dispatch_queue_create("com.apple.gpsd.ikernel", DISPATCH_QUEUE_SERIAL);
        OneiOSGpsdService *service = [[OneiOSGpsdService alloc] initWithQueue:queue];

        signal(SIGTERM, SIG_IGN);
        signal(SIGINT, SIG_IGN);

        dispatch_source_t sigTerm = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGTERM, 0, queue);
        dispatch_source_set_event_handler(sigTerm, ^{
            fprintf(stderr, "ikernel-gpsd: SIGTERM received; releasing /dev/gnss\n");
            [service stopGnssStream];
            exit(0);
        });
        dispatch_resume(sigTerm);

        dispatch_source_t sigInt = dispatch_source_create(DISPATCH_SOURCE_TYPE_SIGNAL, SIGINT, 0, queue);
        dispatch_source_set_event_handler(sigInt, ^{
            fprintf(stderr, "ikernel-gpsd: SIGINT received; releasing /dev/gnss\n");
            [service stopGnssStream];
            exit(0);
        });
        dispatch_resume(sigInt);

        /* NSXPCListener -initWithMachServiceName: is marked unavailable in iOS SDK headers
         * even though iOS Foundation implements it for LaunchDaemons (used by stock gpsd). */
        typedef NSXPCListener *(*InitMachServiceFn)(
            __attribute__((ns_consumed)) id, SEL, NSString *) __attribute__((ns_returns_retained));
        InitMachServiceFn initMach = (InitMachServiceFn)objc_msgSend;
        NSXPCListener *listener =
            initMach([NSXPCListener alloc], sel_registerName("initWithMachServiceName:"), @"com.apple.gpsd");
        listener.delegate = service;
        [listener resume];

        fprintf(stderr, "ikernel-gpsd: listening on Mach service com.apple.gpsd (lazy /dev/gnss)\n");
        dispatch_main();
    }
    return 0;
}
