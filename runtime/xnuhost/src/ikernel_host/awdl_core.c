// SPDX-License-Identifier: BSD-2-Clause-Patent
// Native adapter for the shared AWDL and Apple80211 cores.
#include "awdl_internal.h"
#include "awdl_apple80211.h"
#include "oneios_bt_coex.h"

#include <errno.h>
#include <stdlib.h>

struct native_awdl {
    struct awdl_core core;
    struct a80211_awdl control;
    struct awdl_tsf_clock clock;
    struct oneios_awdl_tsf_map tsf;
    void *ctx;
    uint8_t mac[6], air[6];
    uint64_t now, survey_until, resume_at;
    int shared_phy;
};

// A full three-channel passive search covers every phase in 24 sequences.
#define NATIVE_SURVEY_US (24ull * AWDL_SEQ_US)

extern int native_awdl_radio_start(void *, uint8_t [6]);
extern void native_awdl_radio_stop(void *);
extern int native_awdl_shared_phy(void *);
extern int native_awdl_station_busy(void *, uint64_t);
extern void native_awdl_tune(void *, uint16_t, uint32_t);
extern void native_awdl_peer(void *, const uint8_t [6], int, int8_t);
extern void native_awdl_event(void *, uint32_t, const void *, uint32_t);
extern int native_awdl_transmit(void *, const uint8_t *, size_t, uint16_t, uint64_t, int);
extern void native_awdl_deliver(void *, const uint8_t *, size_t);
extern void native_awdl_log(void *, const char *);

void oneios_native_bt_coex(int active, uint32_t infra, uint16_t opcode, uint8_t *params, uint32_t length)
{
    oneios_bt_coex_le_scan_shape_mode(oneios_bt_coex_le_scan_clamp_mode(active != 0, infra), opcode, params, length);
}

static int start(void *opaque)
{
    struct native_awdl *a = opaque;
    int error = native_awdl_radio_start(a->ctx, a->air);
    if (error)
        return error;
    oneios_awdl_tsf_map_reset(&a->tsf);
    a->resume_at = 0;
    a->survey_until = a->now + NATIVE_SURVEY_US;
    awdl_core_set_addr(&a->core, a->air);
    switch_awdl_core_radio_ready(&a->core, 1);
    return 0;
}

static void stop(void *opaque)
{
    struct native_awdl *a = opaque;
    a->resume_at = 0;
    a->survey_until = 0;
    switch_awdl_core_radio_ready(&a->core, 0);
    native_awdl_radio_stop(a->ctx);
}

static int resume_survey(struct native_awdl *a)
{
    if (!a->resume_at)
        return 0;
    int e = switch_a80211_awdl_resume(&a->control, a->now);
    if (e)
        a->resume_at = a->now + NATIVE_SURVEY_US;
    return e;
}

static int passive_only(const struct native_awdl *a)
{
    const struct awdl_core *c = &a->core;
    if (!a->shared_phy || !c->switch_wildcard_only || !c->switch_search_part ||
        c->switch_timed_peer || c->switch_data_active || c->switch_traffic_active ||
        c->switch_discovery_active || c->switch_service_bytes || c->txq_count || c->seq_fixed)
        return 0;
    for (unsigned i = 0; i < AWDL_MAX_PEERS; ++i)
        if (c->peers[i].used)
            return 0;
    return 1;
}

// Acquire Wonder before the shared control accepts new peer or service work.
// Explicit power requests already call start/stop, even during standby.
static int needs_radio(int32_t type, const uint8_t *data, uint32_t len)
{
    if (type == A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION &&
        len == sizeof(struct a80211_awdl_peer_traffic_registration)) {
        struct a80211_awdl_peer_traffic_registration t;
        memcpy(&t, data, sizeof t);
        return t.version == 1 && t.active == 1 && memcmp(t.address, (uint8_t[6]){0}, 6);
    }
    if (type == A80211_IOC_AWDL_PEER_SERVICE_REQUEST && len >= sizeof(struct a80211_peer_service_request)) {
        struct a80211_peer_service_request s;
        memcpy(&s, data, sizeof s);
        return s.version == 1 && !s.delete_request && s.data_len && s.data_len == len - sizeof s;
    }
    return 0;
}

static int tx(void *opaque, const uint8_t *frame, size_t len, uint16_t freq, uint64_t stay, int no_ack)
{
    struct native_awdl *a = opaque;
    return native_awdl_transmit(a->ctx, frame, len, freq, stay > a->now ? stay - a->now : 0, no_ack);
}

static void deliver(void *opaque, const uint8_t *frame, size_t len)
{
    struct native_awdl *a = opaque;
    uint8_t eth[AWDL_MAX_FRAME];
    if (len > sizeof eth)
        return;
    memcpy(eth, frame, len);
    oneios_awdl_nat_rx(eth, len, a->mac, a->air);
    native_awdl_deliver(a->ctx, eth, len);
}

static void log_line(void *opaque, const char *line)
{
    struct native_awdl *a = opaque;
    native_awdl_log(a->ctx, line);
}

static void peer(void *opaque, const uint8_t addr[6], int present, int8_t rssi)
{
    struct native_awdl *a = opaque;
    native_awdl_peer(a->ctx, addr, present, rssi);
}

static void event(void *opaque, uint32_t id, const void *data, uint32_t len)
{
    struct native_awdl *a = opaque;
    native_awdl_event(a->ctx, id, data, len);
}

struct native_awdl *oneios_native_awdl_new(void *ctx, const uint8_t mac[6], uint16_t channels, uint16_t infra,
                                         const char country[2], uint64_t now)
{
    struct native_awdl *a = calloc(1, sizeof *a);
    if (!a)
        return NULL;
    a->ctx = ctx;
    a->shared_phy = native_awdl_shared_phy(ctx);
    a->now = now;
    memcpy(a->mac, mac, 6);
    struct awdl_config config;
    awdl_config_default(&config, mac);
    const struct awdl_host host = {
        .ctx = a, .tx = tx, .peer = peer, .deliver = deliver, .log = log_line,
    };
    if (awdl_core_init(&a->core, &host, &config)) {
        free(a);
        return NULL;
    }
    const struct a80211_awdl_ops ops = {
        .ctx = a, .start = start, .stop = stop, .post = event, .log = log_line,
    };
    const uint8_t caps[12] = {[4] = 1};
    a80211_awdl_init(&a->control, &a->core, &ops, "awdl0", "en0", caps);
    awdl_tsf_clock_anchor(&a->clock, now, now * 1000);
    awdl_core_set_country(&a->core, country);
    switch_awdl_core_set_channels(&a->core, channels, now);
    awdl_core_set_infra(&a->core, infra, now);
    return a;
}

void oneios_native_awdl_free(struct native_awdl *a)
{
    awdl_core_stop(&a->core);
    stop(a);
    switch_a80211_awdl_refresh(&a->control);
    free(a);
}

int oneios_native_awdl_request(struct native_awdl *a, int parent, int set, int32_t type, int32_t *val,
                              uint8_t *data, uint32_t *len, uint32_t capacity, uint64_t now)
{
    a->now = now;
    if (parent && type == A80211_IOC_VIRTUAL_IF_STATE && set)
        return switch_a80211_awdl_parent_state(&a->control, data, *len);
    if (a->resume_at && set && data && len && *len <= capacity && needs_radio(type, data, *len)) {
        const int e = resume_survey(a);
        if (e)
            return e;
    }
    int error = a80211_awdl_request(&a->control, set, type, val, data, len, capacity, now);
    if (!error && set) {
        const struct a80211_awdl *f = &a->control;
        const int wildcard = f->traffic_registrations && !f->peer_traffic_registrations &&
                             !f->switch_activation_explicit && !a->core.switch_service_bytes;
        switch_awdl_sched_wildcard(&a->core, wildcard, now);
    }
    return error;
}

void oneios_native_awdl_infra(struct native_awdl *a, uint16_t freq, uint64_t now)
{
    a->now = now;
    if (freq != a->core.infra_mhz && a->resume_at)
        a->resume_at = now ? now : 1;
    awdl_core_set_infra(&a->core, freq, now);
}

uint64_t oneios_native_awdl_timer(struct native_awdl *a, uint64_t now)
{
    a->now = now;
    if (a->resume_at && (now < a->resume_at || resume_survey(a)))
        return a->resume_at;
    // A split wildcard search already wakes at each sequence boundary. Sample
    // only then, before the shared scheduler builds and advertises the next part.
    if (a->core.switch_search_part && now >= awdl_sched_next(&a->core)) {
        a->core.switch_station_busy = native_awdl_station_busy(a->ctx, now) != 0;
        if ((a->core.switch_station_busy || now >= a->survey_until) && passive_only(a)) {
            // Retain the subscription but relinquish the shared radio. The
            // poll deadline starts the next survey, and a user request or
            // TAP traffic can wake it immediately.
            switch_a80211_awdl_suspend(&a->control);
            stop(a);
            a->resume_at = now + 4 * NATIVE_SURVEY_US;
            return a->resume_at;
        }
    }
    // A pass boundary or peer timeout can change the current slot. TX already
    // tunes synchronously. For listening, follow the newly installed sequence.
    uint64_t deadline = awdl_core_timer(&a->core, now);
    if (switch_awdl_core_ready(&a->core)) {
        uint64_t end = awdl_eaw_start(&a->core, now) + AWDL_EAW_US;
        native_awdl_tune(a->ctx, awdl_chan_freq(awdl_core_channel_at(&a->core, now)), (uint32_t)(end - now));
    }
    switch_a80211_awdl_refresh(&a->control);
    return deadline;
}

void oneios_native_awdl_output(struct native_awdl *a, uint8_t *eth, size_t len, uint64_t now)
{
    a->now = now;
    if (resume_survey(a) || !switch_awdl_core_ready(&a->core))
        return;
    oneios_awdl_nat_tx(eth, len, a->mac, a->air);
    awdl_core_output(&a->core, eth, len, now);
}

void oneios_native_awdl_rx(struct native_awdl *a, const uint8_t *frame, size_t len, uint64_t tsf, uint16_t freq,
                          int8_t rssi, uint64_t now)
{
    a->now = now;
    uint64_t local = tsf ? oneios_awdl_tsf_map_sample(&a->tsf, &a->clock, tsf, now * 1000) : now;
    const struct awdl_rx_meta meta = {.tsf = local, .freq_mhz = freq, .rssi = rssi};
    if (awdl_core_rx(&a->core, frame, len, &meta)) {
        uint8_t data[A80211_RING_MAX_PAYLOAD];
        size_t size = switch_a80211_awdl_action_rx(data, sizeof data, frame, len, &meta);
        if (size)
            event(a, A80211_M_AWDL_ACTION_FRAME_RX, data, (uint32_t)size);
    }
}

void oneios_native_awdl_done(struct native_awdl *a, uint16_t token, int outcome, uint64_t now)
{
    a->now = now;
    switch_awdl_core_tx_done(&a->core, token, (enum switch_awdl_tx_outcome)outcome, now, now);
}
