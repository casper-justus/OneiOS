// SPDX-License-Identifier: BSD-2-Clause-Patent
// Exercise the same adapter xnuhost links. Only its Rust radio and TAP callbacks are replaced.
#include "../../../../runtime/xnuhost/src/ikernel_host/awdl_core.c"

#include <assert.h>

struct radio {
    struct native_awdl *link;
    uint16_t freq;
    int peers;
    unsigned retunes, mifs, away, visits[3];
    int busy;
    unsigned starts, stops;
    int shared, fail_start;
    unsigned samples;
    uint64_t last_sample, left_home, away_us;
};

int native_awdl_radio_start(void *ctx, uint8_t air[6])
{
    struct radio *r = ctx;
    ++r->starts;
    if (r->fail_start)
        return EBUSY;
    memcpy(air, r->link->mac, 6);
    return 0;
}

void native_awdl_radio_stop(void *ctx)
{
    ++((struct radio *)ctx)->stops;
}

int native_awdl_shared_phy(void *ctx)
{
    return ((struct radio *)ctx)->shared;
}

int native_awdl_station_busy(void *ctx, uint64_t now)
{
    struct radio *r = ctx;
    ++r->samples;
    r->last_sample = now;
    return r->busy;
}

void native_awdl_log(void *ctx, const char *line)
{
    (void)ctx;
    (void)line;
}

void native_awdl_event(void *ctx, uint32_t id, const void *data, uint32_t len)
{
    (void)ctx;
    (void)id;
    (void)data;
    (void)len;
}

void native_awdl_deliver(void *ctx, const uint8_t *frame, size_t len)
{
    (void)ctx;
    (void)frame;
    (void)len;
}

void native_awdl_peer(void *ctx, const uint8_t addr[6], int present, int8_t rssi)
{
    (void)addr;
    (void)rssi;
    struct radio *r = ctx;
    r->peers += present ? 1 : -1;
}

void native_awdl_tune(void *ctx, uint16_t freq, uint32_t dwell)
{
    struct radio *r = ctx;
    const uint64_t now = r->link->now;
    const struct awdl_core *c = &r->link->core;
    assert(freq == awdl_chan_freq(awdl_core_channel_at(c, now)));
    assert(dwell == AWDL_EAW_US - (now - awdl_eaw_start(c, now)));
    if (freq && r->freq != freq) {
        if (freq != c->infra_mhz)
            r->left_home = now;
        else if (r->left_home)
            r->away_us += now - r->left_home;
        r->freq = freq;
        r->retunes++;
    }
}

int native_awdl_transmit(void *ctx, const uint8_t *frame, size_t len, uint16_t freq, uint64_t dwell, int no_ack)
{
    struct radio *r = ctx;
    struct awdl_af af;
    const unsigned slot = (awdl_core_aw_seq(&r->link->core, r->link->now) / AWDL_EAW_AWS) % AWDL_SEQ_SLOTS;
    struct awdl_msdu m;
    if (awdl_data_msdus(frame, len, &m, 1, NULL, NULL)) {
        // The queued multicast below has its first transmit window in slot 10.
        assert(no_ack && m.ethertype == 0x86dd && slot == 10 && freq == r->freq);
        return 0;
    }
    assert(no_ack && !awdl_af_parse(frame, len, &af));
    assert(af.chanseq.count == AWDL_SEQ_SLOTS && awdl_chan_freq(af.chanseq.chan[slot]) == freq);
    assert(!memcmp(af.chanseq.chan, awdl_core_sequence(&r->link->core), sizeof af.chanseq.chan));
    native_awdl_tune(ctx, freq, (uint32_t)dwell);
    if (af.subtype == AWDL_SUBTYPE_MIF) {
        assert(freq == 2437 || freq == 5220 || freq == 5745);
        r->visits[freq == 2437 ? 0 : freq == 5220 ? 1 : 2] |= 1u << slot;
        r->away += freq != r->link->core.infra_mhz;
        ++r->mifs;
    }
    return 0;
}

static void control(struct radio *r, int type, void *data, uint32_t len)
{
    int32_t value = 0;
    assert(!oneios_native_awdl_request(r->link, 0, 1, type, &value, data, &len, len, r->link->now));
}

static void open_radio(struct radio *r, uint16_t mask, uint16_t home, uint8_t id, uint64_t now)
{
    const uint8_t mac[6] = {2, 0, 0, 0, 0, id};
    r->freq = home;
    r->link = oneios_native_awdl_new(r, mac, mask, home, "IN", now);
    assert(r->link);
    struct a80211_awdl_peer_traffic_registration wildcard = {.version = 1, .active = 1};
    control(r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &wildcard, sizeof wildcard);
}

// Drive the clock at the adapter's deadlines. The Rust worker rounds to milliseconds before poll().
static void advance(struct radio *r, uint64_t start, uint64_t end)
{
    for (uint64_t now = start; now < end;) {
        const uint64_t next = oneios_native_awdl_timer(r->link, now);
        assert(next > now && next != UINT64_MAX);
        assert(r->freq == awdl_chan_freq(awdl_core_channel_at(&r->link->core, now)));
        now += (next - now + 999) / 1000 * 1000;
    }
    oneios_native_awdl_timer(r->link, end);
}

static void sweep(uint16_t mask, uint16_t home, int explicit_activation, int busy)
{
    struct radio r = {.busy = busy};
    // The first activation need not coincide with the start of an AW.
    const uint64_t start = explicit_activation ? 0 : 14000;
    open_radio(&r, mask, home, 1, start);
    if (explicit_activation) {
        struct a80211_awdl_sync_enabled sync = {.version = 1, .enabled = 1};
        control(&r, A80211_IOC_AWDL_SYNC_ENABLED, &sync, sizeof sync);
    }
    const unsigned bands = (mask & 1u) + ((mask >> 1) & 1u) + (mask >> 2);
    const uint64_t sweep_us = 8u * bands * AWDL_SEQ_US;
    const int spread = busy && !explicit_activation && bands > 1;
    advance(&r, start, sweep_us);
    const unsigned away = (explicit_activation ? 2u : 1u) * (bands - 1u) * AWDL_SEQ_SLOTS;
    assert(r.away == (spread ? away / 2 : away));
    assert(r.retunes == 2u * r.away);
    assert(r.away_us <= r.away * (AWDL_EAW_US + AWDL_SLOT_GUARD_US + 1000u));
    assert(r.away_us >= r.away * (AWDL_EAW_US - AWDL_SLOT_GUARD_US - 1000u));
    if (mask == 7)
        printf("  native %s search at %u MHz: %u retunes, %u/%u MIFs away, %llu us away in %llu us\n",
               explicit_activation ? "explicit" : spread ? "busy wildcard" : "wildcard", home, r.retunes, r.away,
               r.mifs, (unsigned long long)r.away_us, (unsigned long long)sweep_us);
    if (spread)
        advance(&r, sweep_us, 2 * sweep_us);
    const uint64_t end = spread ? 2 * sweep_us : sweep_us;
    for (unsigned i = 0; i < 3; ++i)
        assert(r.visits[i] == ((mask & (1u << i)) ? 0xffffu : 0u));
    assert(r.mifs == end / AWDL_EAW_US);
    assert(r.away == away);
    assert(r.freq == home && r.retunes == 2u * r.away);
    assert(r.samples == (explicit_activation || bands == 1 ? 0 : end / AWDL_SEQ_US));
    oneios_native_awdl_free(r.link);
}

static void varying_load(void)
{
    struct radio r = {0};
    open_radio(&r, 7, 5220, 1, 0);
    // Arbitrary changes of load must retain the sweep clock, even at pass boundaries.
    for (unsigned cycle = 0; cycle < 48; ++cycle) {
        r.busy = (cycle % 5) < 3;
        advance(&r, cycle * AWDL_SEQ_US, (cycle + 1) * AWDL_SEQ_US);
    }
    assert(r.samples == 48 && r.retunes > 64 && r.retunes < 128);
    assert(r.visits[0] == 0xffff && r.visits[1] == 0xffff && r.visits[2] == 0xffff);
    oneios_native_awdl_free(r.link);
}

static void queued_multicast(void)
{
    struct radio r = {.busy = 1};
    open_radio(&r, 7, 5220, 1, 0);
    const struct awdl_core *c = &r.link->core;
    const uint64_t now = 2 * AWDL_SEQ_US + AWDL_EAW_US + 10000;
    advance(&r, 0, now);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 1);
    uint8_t eth[54] = {0x33, 0x33, 0, 0, 0, 0xfb, [12] = 0x86, 0xdd, 0x60};
    memcpy(eth + 6, r.link->mac, 6);
    oneios_native_awdl_output(r.link, eth, sizeof eth, now);
    oneios_native_awdl_timer(r.link, now);
    assert(c->txq_count == 1 && awdl_slots_away(c->cfg.seq, 5220) == 4);
    advance(&r, now, 3 * AWDL_SEQ_US);
    assert(!c->txq_count && c->stats.data_tx == 1 && !c->stats.data_drop);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 1);
    oneios_native_awdl_free(r.link);
}

static void burst_recovery(void)
{
    struct radio r = {0};
    open_radio(&r, 7, 5220, 1, 0);
    const struct awdl_core *c = &r.link->core;
    advance(&r, 0, 2 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 2);
    r.busy = 1;
    advance(&r, 2 * AWDL_SEQ_US, 3 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 1);
    r.busy = 0;
    advance(&r, 3 * AWDL_SEQ_US, 4 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 2);
    r.busy = 1;
    advance(&r, 4 * AWDL_SEQ_US, 5 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 1);
    struct a80211_awdl_sync_enabled sync = {.version = 1, .enabled = 1};
    control(&r, A80211_IOC_AWDL_SYNC_ENABLED, &sync, sizeof sync);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 4);
    advance(&r, 5 * AWDL_SEQ_US, 8 * AWDL_SEQ_US);
    assert(r.last_sample == 5 * AWDL_SEQ_US);
    oneios_native_awdl_free(r.link);
}

static void roam(void)
{
    struct radio r = {.busy = 1};
    open_radio(&r, 7, 5220, 1, 0);
    struct awdl_core *c = &r.link->core;
    oneios_native_awdl_timer(r.link, 2 * AWDL_SEQ_US);
    assert(r.freq == 5745 && awdl_slots_away(c->cfg.seq, 5220) == 1);
    oneios_native_awdl_infra(r.link, 2437, 3 * AWDL_SEQ_US);
    oneios_native_awdl_timer(r.link, 3 * AWDL_SEQ_US);
    assert(r.freq == 2437 && c->cfg.seq[2].number == 149 && c->cfg.seq[10].number == 44);
    oneios_native_awdl_infra(r.link, 0, 4 * AWDL_SEQ_US);
    oneios_native_awdl_timer(r.link, 6 * AWDL_SEQ_US);
    assert(r.last_sample == 2 * AWDL_SEQ_US);
    for (unsigned i = 0; i < AWDL_SEQ_SLOTS; ++i)
        assert(c->cfg.seq[i].number == 149);
    oneios_native_awdl_infra(r.link, 5745, 7 * AWDL_SEQ_US);
    r.busy = 0;
    oneios_native_awdl_timer(r.link, 9 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5745) == 2);
    struct awdl_chan fixed[AWDL_SEQ_SLOTS] = {{44, 115}, {6, 81}};
    awdl_core_set_sequence(c, fixed, 9 * AWDL_SEQ_US);
    oneios_native_awdl_timer(r.link, 13 * AWDL_SEQ_US);
    assert(!memcmp(c->cfg.seq, fixed, sizeof fixed));
    oneios_native_awdl_free(r.link);
}

static void takeover(int untimed_first, int busy)
{
    struct radio r = {.busy = busy}, other = {0};
    const unsigned wildcard_slots = busy ? 1 : 2;
    open_radio(&r, 7, 5220, 1, 0);
    struct awdl_core *c = &r.link->core;
    const uint64_t now = 2 * AWDL_SEQ_US + 14000;
    // No transmission due at the late wake. Listening must use the new pass immediately.
    oneios_native_awdl_timer(r.link, 2 * AWDL_SEQ_US - 1000);
    oneios_native_awdl_timer(r.link, now);
    assert(r.freq == 5745 && r.retunes == 1 && awdl_slots_away(c->cfg.seq, 5220) == wildcard_slots);

    struct a80211_awdl_peer_traffic_registration t = {.version = 1, .address = {2, 0, 0, 0, 0, 2}, .active = 1};
    control(&r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &t, sizeof t);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 4);
    t.active = 0;
    control(&r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &t, sizeof t);
    assert(awdl_slots_away(c->cfg.seq, 5220) == wildcard_slots);

    const uint8_t browse[] = {1, 18, 0, 0, 0, 0, 0, 8, '_', 'a', 'i', 'r', 'd', 'r', 'o', 'p', 0xc0, 0x0c, 0, 12, 1};
    struct a80211_peer_service_request service = {.version = 1, .data_len = sizeof browse};
    uint8_t data[sizeof service + sizeof browse];
    memcpy(data, &service, sizeof service);
    memcpy(data + sizeof service, browse, sizeof browse);
    control(&r, A80211_IOC_AWDL_PEER_SERVICE_REQUEST, data, sizeof data);
    assert(awdl_slots_away(c->cfg.seq, 5220) == 4);
    service.delete_request = 1;
    service.data_len = 0;
    control(&r, A80211_IOC_AWDL_PEER_SERVICE_REQUEST, &service, sizeof service);
    assert(awdl_slots_away(c->cfg.seq, 5220) == wildcard_slots);

    // A real MIF halfway through search must install the timed schedule before RX returns.
    open_radio(&other, 4, 5745, 2, 0);
    uint8_t frame[AWDL_MAX_FRAME];
    const size_t len = awdl_core_build_af(&other.link->core, AWDL_SUBTYPE_MIF, now, frame, sizeof frame);
    assert(len);
    if (untimed_first) {
        // A valid AWDL action header without the sync TLV is enough to end the split.
        oneios_native_awdl_rx(r.link, frame, 24 + 16, 0, r.freq, -40, now);
        assert(!c->switch_timed_peer && awdl_slots_away(c->cfg.seq, 5220) == 4);
        oneios_native_awdl_timer(r.link, now);
        assert(awdl_slots_away(c->cfg.seq, 5220) == 4 && r.retunes == 1);
    }
    oneios_native_awdl_rx(r.link, frame, len, 0, r.freq, -40, now);
    assert(r.peers == 1 && c->switch_timed_peer);
    assert(c->cfg.seq[0].number == 44 && c->cfg.seq[2].number == 149 && c->cfg.seq[8].number == 6);
    oneios_native_awdl_timer(r.link, now);
    assert(r.freq == 5220 && r.retunes == 2);
    t.active = 1;
    control(&r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &t, sizeof t);
    assert(c->cfg.seq[9].number == 149 && c->cfg.seq[11].number == 149);
    t.active = 0;
    control(&r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &t, sizeof t);
    const uint64_t expired = now + AWDL_PEER_TIMEOUT_US + AWDL_EAW_US;
    advance(&r, now, expired);
    assert(!r.peers && !c->switch_timed_peer);
    advance(&r, expired, expired + 2 * AWDL_SEQ_US);
    assert(awdl_slots_away(c->cfg.seq, 5220) == wildcard_slots);
    oneios_native_awdl_free(other.link);
    oneios_native_awdl_free(r.link);
}

static void shared_passive_lifetime(void)
{
    struct radio r = {.shared = 1};
    open_radio(&r, 7, 5220, 1, 0);
    const uint64_t sweep = 24 * AWDL_SEQ_US;
    advance(&r, 0, sweep - 1000);
    assert(r.starts == 1 && !r.stops && r.mifs == 384);
    for (unsigned i = 0; i < 3; ++i)
        assert(r.visits[i] == 0xffffu);
    const uint64_t next = oneios_native_awdl_timer(r.link, sweep);
    assert(r.stops == 1 && !switch_a80211_awdl_active(&r.link->control));
    assert(next > sweep && next < sweep + 120000000);
    assert(oneios_native_awdl_timer(r.link, next - 1) == next);
    assert(r.starts == 1 && r.mifs == 384);
    r.fail_start = 1;
    const uint64_t retry = oneios_native_awdl_timer(r.link, next);
    assert(retry > next && retry != UINT64_MAX && r.starts == 2);
    assert(!switch_a80211_awdl_active(&r.link->control));
    r.fail_start = 0;
    oneios_native_awdl_timer(r.link, retry);
    assert(r.starts == 3 && switch_a80211_awdl_active(&r.link->control));
    oneios_native_awdl_free(r.link);
}

enum shared_request { WAKE_SYNC, WAKE_PEER, WAKE_BROWSE, WAKE_PACKET, WAKE_ROAM, CANCEL, UNREGISTER, FAIL_PEER };

static void shared_request(enum shared_request which)
{
    struct radio r = {.busy = 1, .shared = 1};
    open_radio(&r, 7, 5220, 1, 0);
    const uint64_t now = AWDL_SEQ_US;
    oneios_native_awdl_timer(r.link, 0);
    const uint64_t due = oneios_native_awdl_timer(r.link, now);
    assert(r.starts == 1 && r.stops == 1 && !switch_a80211_awdl_active(&r.link->control));
    assert(due > now && due < now + 120000000);
    struct a80211_awdl_sync_enabled sync = {.version = 1, .enabled = which == WAKE_SYNC};
    struct a80211_awdl_peer_traffic_registration reg = {.version = 1};
    const uint8_t browse[] = {1, 18, 0, 0, 0, 0, 0, 8, '_', 'a', 'i', 'r', 'd', 'r', 'o', 'p', 0xc0, 0x0c, 0, 12, 1};
    struct a80211_peer_service_request service = {.version = 1, .data_len = sizeof browse};
    uint8_t data[sizeof service + sizeof browse];
    uint8_t eth[54] = {0x33, 0x33, 0, 0, 0, 0xfb, [12] = 0x86, 0xdd, 0x60};
    switch (which) {
    case WAKE_SYNC:
    case CANCEL:
        control(&r, A80211_IOC_AWDL_SYNC_ENABLED, &sync, sizeof sync);
        break;
    case WAKE_PEER:
    case UNREGISTER:
        if (which == WAKE_PEER) {
            reg.active = 1;
            reg.address[0] = 2;
        }
        control(&r, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &reg, sizeof reg);
        break;
    case FAIL_PEER: {
        reg.active = 1;
        reg.address[0] = 2;
        r.fail_start = 1;
        int32_t val = 0;
        uint32_t len = sizeof reg;
        assert(oneios_native_awdl_request(r.link, 0, 1, A80211_IOC_AWDL_PEER_TRAFFIC_REGISTRATION, &val,
                                          (uint8_t *)&reg, &len, len, now) == EBUSY);
        assert(!r.link->control.peer_traffic_registrations && !switch_a80211_awdl_active(&r.link->control));
        oneios_native_awdl_free(r.link);
        return;
    }
    case WAKE_BROWSE:
        memcpy(data, &service, sizeof service);
        memcpy(data + sizeof service, browse, sizeof browse);
        control(&r, A80211_IOC_AWDL_PEER_SERVICE_REQUEST, data, sizeof data);
        assert(r.link->core.switch_service_bytes);
        break;
    case WAKE_PACKET:
        memcpy(eth + 6, r.link->mac, 6);
        oneios_native_awdl_output(r.link, eth, sizeof eth, now);
        assert(r.link->core.txq_count == 1);
        break;
    case WAKE_ROAM:
        oneios_native_awdl_infra(r.link, 2437, now);
        break;
    }
    if (which == CANCEL || which == UNREGISTER) {
        oneios_native_awdl_output(r.link, eth, sizeof eth, now);
        assert(oneios_native_awdl_timer(r.link, due) == UINT64_MAX);
        assert(r.starts == 1 && !r.link->control.enabled && !r.link->core.txq_count);
    } else {
        oneios_native_awdl_timer(r.link, now);
        assert(r.starts == 2 && switch_a80211_awdl_active(&r.link->control));
        if (which != WAKE_PACKET)
            advance(&r, now, now + 5 * AWDL_SEQ_US);
        assert(switch_a80211_awdl_active(&r.link->control));
    }
    oneios_native_awdl_free(r.link);
}

void test_native_main(void)
{
    shared_passive_lifetime();
    for (int which = WAKE_SYNC; which <= FAIL_PEER; ++which)
        shared_request((enum shared_request)which);
    for (uint16_t mask = 1; mask <= 7; ++mask) {
        if (mask & 2u) {
            sweep(mask, 5220, 0, 0);
            sweep(mask, 5220, 0, 1);
        }
        if (mask & 4u) {
            sweep(mask, 5745, 0, 0);
            sweep(mask, 5745, 0, 1);
        }
    }
    sweep(7, 5220, 1, 1);
    burst_recovery();
    varying_load();
    queued_multicast();
    roam();
    takeover(0, 0);
    takeover(1, 0);
    takeover(0, 1);
    takeover(1, 1);
}
