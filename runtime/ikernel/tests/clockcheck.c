// SPDX-License-Identifier: GPL-3.0-or-later
// Native iOS guest test. Only local clock reads and one Mach deadline.
// See docs/port-handoff/clockcheck.md. Never print wall times or identifiers.
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <errno.h>
#include <inttypes.h>
#include <mach/clock.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <uuid/uuid.h>

static mach_timebase_info_data_t tb;

static void check(int ok, const char *what, int code)
{
    if (!ok) {
        fprintf(stderr, "clockcheck fail check=%s code=%d\n", what, code);
        exit(1);
    }
}

static void mach_check(kern_return_t kr, const char *what)
{
    check(kr == KERN_SUCCESS, what, kr);
}

// Split before multiplying to handle the whole uptime. Mach and the local
// TimeSync services truncate fractional nanoseconds in the forward direction.
static uint64_t nanos(uint64_t ticks)
{
    uint64_t whole = ticks / tb.denom;
    uint64_t fraction = ticks % tb.denom * tb.numer / tb.denom;
    check(whole <= (UINT64_MAX - fraction) / tb.numer, "tick_range", 0);
    return whole * tb.numer + fraction;
}

static uint64_t usecs(struct timeval t)
{
    check(t.tv_sec >= 0 && t.tv_usec >= 0 && t.tv_usec < 1000000, "timeval_range", 0);
    return (uint64_t)t.tv_sec * 1000000 + t.tv_usec;
}

static uint64_t wall_us(void)
{
    struct timeval t;
    if (gettimeofday(&t, NULL))
        check(0, "gettimeofday", errno);
    return usecs(t);
}

static uint64_t read_session(uuid_t uuid)
{
    struct timeval boot;
    size_t size = sizeof boot;
    if (sysctlbyname("kern.boottime", &boot, &size, NULL, 0))
        check(0, "boottime", errno);
    check(size == sizeof boot && boot.tv_sec > 0, "boot_format", 0);

    char text[37] = {0};
    size = sizeof text;
    if (sysctlbyname("kern.bootsessionuuid", text, &size, NULL, 0))
        check(0, "boot_uuid", errno);
    check(size == sizeof text && !text[36] && uuid_parse(text, uuid) == 0 && !uuid_is_null(uuid),
          "uuid_format", 0);
    return usecs(boot);
}

static uint64_t clock_ns(clock_serv_t service, const char *what)
{
    mach_timespec_t now;
    mach_check(clock_get_time(service, &now), what);
    check(now.tv_nsec >= 0 && now.tv_nsec < 1000000000, "timespec_range", 0);
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

struct reading {
    uint64_t system_ns, calendar_us, system_span_ns, wall_span_us, boot_gap_us;
};

static struct reading observe(clock_serv_t system, clock_serv_t calendar, uint64_t boot_us)
{
    uint64_t lo = nanos(mach_absolute_time());
    uint64_t system_ns = clock_ns(system, "system_read");
    uint64_t hi = nanos(mach_absolute_time());
    check(lo <= system_ns && system_ns <= hi, "system_bracket", 0);

    uint64_t before = wall_us();
    uint64_t calendar_us = clock_ns(calendar, "calendar_read") / 1000;
    uint64_t after = wall_us();
    uint64_t end = nanos(mach_absolute_time());
    check(before <= calendar_us && calendar_us <= after, "calendar_bracket", 0);
    check(end >= hi && calendar_us >= boot_us, "epoch_order", 0);

    // Remove the measured sampling window from the boot-epoch discrepancy.
    // Match the host commpage test's limit for a fresh session. Corrections to
    // real time can move the wall clock independently of the boot counter.
    uint64_t age = calendar_us - boot_us;
    uint64_t min_us = hi / 1000, max_us = end / 1000;
    uint64_t gap = age < min_us ? min_us - age : age > max_us ? age - max_us : 0;
    check(gap < 100000, "boot_correlation", 0);
    return (struct reading){system_ns, calendar_us, hi - lo, after - before, gap};
}

static uint64_t identifier(io_service_t service)
{
    CFTypeRef value = IORegistryEntryCreateCFProperty(service, CFSTR("ClockIdentifier"), NULL, 0);
    int64_t id = 0;
    check(value && CFGetTypeID(value) == CFNumberGetTypeID() &&
              CFNumberGetValue(value, kCFNumberSInt64Type, &id) && id > 0,
          "clock_property", 0);
    CFRelease(value);
    return (uint64_t)id;
}

static io_connect_t open_clock(io_service_t service)
{
    io_connect_t client = IO_OBJECT_NULL;
    mach_check(IOServiceOpen(service, mach_task_self(), 42, &client), "open_local_clock");
    mach_check(IOObjectRelease(service), "service_release");
    check(client != IO_OBJECT_NULL, "clock_client", 0);
    return client;
}

static void scalar(io_connect_t client, uint32_t selector, const uint64_t *in, uint32_t n,
                   uint64_t *out, uint32_t count, const char *what)
{
    uint32_t received = count;
    mach_check(IOConnectCallScalarMethod(client, selector, in, n, out, &received), what);
    check(received == count, "scalar_count", (int)selector);
}

static void check_service(int64_t id)
{
    CFMutableDictionaryRef match = IOServiceMatching("IOTimeSyncService");
    CFNumberRef number = CFNumberCreate(NULL, kCFNumberSInt64Type, &id);
    check(match && number, "match_alloc", 0);
    const void *key = CFSTR("ClockIdentifier"), *value = number;
    CFDictionaryRef properties = CFDictionaryCreate(NULL, &key, &value, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    check(properties != NULL, "property_match", 0);
    CFDictionarySetValue(match, CFSTR("IOPropertyMatch"), properties);
    CFRelease(properties);
    CFRelease(number);
    io_service_t service = IOServiceGetMatchingService(kIOMainPortDefault, match);
    check(service && identifier(service) == (uint64_t)id, "service_match", 0);
    uint64_t registry_id = 0;
    mach_check(IORegistryEntryGetRegistryEntryID(service, &registry_id), "registry_id");
    check(registry_id == (uint64_t)id, "service_id", 0);

    io_connect_t client = open_clock(service);
    uint64_t rate[2], converted[2], roundtrip[2];
    scalar(client, 3, NULL, 0, rate, 2, "service_rate");
    check(rate[0] == tb.numer && rate[1] == tb.denom, "timebase_match", 0);
    // Three adjacent ticks span every fractional ns at 125/3. 24B156 local
    // Mach conversions carry a second, zero-valued word in both directions.
    uint64_t now = mach_absolute_time();
    check(now >= 2, "sample_range", 0);
    for (unsigned delta = 0; delta < 3; delta++) {
        const uint64_t sample[2] = {now - delta, 0};
        scalar(client, 0, sample, 2, converted, 2, "ticks_to_ns");
        check(converted[0] == nanos(sample[0]) && converted[1] == 0, "ns_value", 0);
        scalar(client, 1, converted, 2, roundtrip, 2, "ns_to_ticks");
        check(roundtrip[0] == sample[0] && roundtrip[1] == 0, "tick_roundtrip", 0);
    }
    mach_check(IOServiceClose(client), "service_close");
}

static void check_local_clocks(void)
{
    CFMutableDictionaryRef match = IOServiceMatching("IOTimeSyncClockManager");
    check(match != NULL, "manager_match", 0);
    io_service_t manager = IOServiceGetMatchingService(kIOMainPortDefault, match);
    check(manager != IO_OBJECT_NULL, "manager_missing", 0);
    uint64_t base = identifier(manager);
    io_connect_t client = open_clock(manager);
    uint64_t reported = 0, uses_mach = 0;
    scalar(client, 0, NULL, 0, &reported, 1, "manager_id");
    scalar(client, 15, NULL, 0, &uses_mach, 1, "manager_timebase");
    mach_check(IOServiceClose(client), "manager_close");
    check(base == reported && base < INT64_MAX && uses_mach == 1, "local_domain", 0);
    check_service((int64_t)base);
    check_service((int64_t)base + 1);
}

int main(void)
{
    mach_check(mach_timebase_info(&tb), "timebase");
    check(tb.numer && tb.denom && (uint64_t)tb.numer * 3 == (uint64_t)tb.denom * 125, "iphone_rate", 0);
    host_t host = mach_host_self();
    clock_serv_t system, calendar;
    mach_check(host_get_clock_service(host, SYSTEM_CLOCK, &system), "system_service");
    mach_check(host_get_clock_service(host, CALENDAR_CLOCK, &calendar), "calendar_service");
    check(MACH_PORT_VALID(system) && MACH_PORT_VALID(calendar) && system != calendar, "clock_ports", 0);

    uuid_t first_id, last_id;
    uint64_t boot_us = read_session(first_id);
    struct reading a = observe(system, calendar, boot_us);
    uint64_t start = mach_absolute_time();
    uint64_t deadline = start + 10000000ULL * tb.denom / tb.numer; // 10 ms, one blocking guest deadline
    mach_check(mach_wait_until(deadline), "wait_until");
    uint64_t wake = mach_absolute_time();
    check(wake >= deadline, "early_wakeup", 0);
    struct reading b = observe(system, calendar, boot_us);
    check(b.system_ns > a.system_ns && b.calendar_us > a.calendar_us, "clock_progress", 0);
    check(read_session(last_id) == boot_us && !uuid_compare(first_id, last_id), "session_change", 0);
    mach_port_deallocate(mach_task_self(), system);
    mach_port_deallocate(mach_task_self(), calendar);
    mach_port_deallocate(mach_task_self(), host);
    check_local_clocks();

    printf("clockcheck ok tb=%u/%u wait_us=%" PRIu64 " system_span_ns=%" PRIu64
           " wall_span_us=%" PRIu64 " boot_gap_us=%" PRIu64 " uuid_stable=1 local_clocks=2\n",
           tb.numer, tb.denom, nanos(wake - start) / 1000,
           a.system_span_ns > b.system_span_ns ? a.system_span_ns : b.system_span_ns,
           a.wall_span_us > b.wall_span_us ? a.wall_span_us : b.wall_span_us,
           a.boot_gap_us > b.boot_gap_us ? a.boot_gap_us : b.boot_gap_us);
    return 0;
}
