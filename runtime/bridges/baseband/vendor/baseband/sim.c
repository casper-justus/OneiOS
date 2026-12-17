// SPDX-License-Identifier: MIT
// baseband=sim: a canned QRTR endpoint for a boot with no modem. send() answers on the spot into a socketpair; recv() reads
// it. The name service lists a few modem services (ports made up); every request gets result success, a few with the
// content CommCenter's first questions need to see something (UIM card status: a ready USIM on the secondary subscription).
#define _GNU_SOURCE
#include "../qmi/qmi.h"
#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

typedef struct { qmi_transport t; int fd[2]; } sim_t;      // fd[0]: the proxy's side, fd[1]: the endpoint's

static const struct { uint32_t service, port, version; } services[] = {
  { 1, 102, 1 }, { 2, 110, 1 }, { 3, 89, 1 }, { 5, 106, 1 }, { 9, 87, 2 }, { 10, 96, 2 }, { 11, 98, 1 }, { 12, 94, 1 }, { 0x1a, 114, 1 }, { 0x30, 99, 1 }, { 0x24, 120, 1 },
};
#define NSVC (sizeof services / sizeof *services)

static unsigned sim_uim_open_count = 0;
static unsigned sim_uim_close_count = 0;
unsigned br_bb_sim_uim_open_count(void) { return __atomic_load_n(&sim_uim_open_count, __ATOMIC_RELAXED); }
unsigned br_bb_sim_uim_close_count(void) { return __atomic_load_n(&sim_uim_close_count, __ATOMIC_RELAXED); }

static void w32(uint8_t *p, uint32_t v) { memcpy(p, &v, 4); }
static uint32_t r32(const uint8_t *p) { uint32_t v; memcpy(&v, p, 4); return v; }

static void put(sim_t *s, uint32_t node, uint32_t port, const void *data, size_t n)
{
  uint8_t frame[QMI_BUF + 8];
  if (n > QMI_BUF) return;
  w32(frame, node); w32(frame + 4, port); memcpy(frame + 8, data, n);
  (void)!write(s->fd[1], frame, n + 8);
}

static int sim_send(qmi_transport *t, uint32_t node, uint32_t port, const void *data, size_t length)
{
  sim_t *s = (sim_t *)t;
  (void)node;
  if (port == QRTR_PORT_CTRL) {
    if (length >= 4 && r32(data) == 10) {                       // NEW_LOOKUP: every server, then the all-zero end
      uint32_t want = length >= 8 ? r32((const uint8_t *)data + 4) : 0;
      for (unsigned i = 0; i < NSVC; i++) {
        if (want && services[i].service != want) continue;
        uint8_t e[20] = { 0 };
        w32(e, 4); w32(e + 4, services[i].service); w32(e + 8, services[i].version); w32(e + 12, 0); w32(e + 16, services[i].port);
        put(s, 0, QRTR_PORT_CTRL, e, 20);
      }
      uint8_t end[20] = { 0 };
      w32(end, 4);
      put(s, 0, QRTR_PORT_CTRL, end, 20);
    }
    return (int)length;
  }
  unsigned service = 0;
  for (unsigned i = 0; i < NSVC; i++) if (services[i].port == port) service = services[i].service;
  qmi_msg q;
  if (!service || !qmi_parse(data, length, &q) || q.type != QMI_REQUEST) return (int)length;
  qmi_buf b;
  qmi_msg_begin(&b, QMI_RESPONSE, q.txn, q.msg);
  uint8_t ok[4] = { 0, 0, 0, 0 };
  qmi_tlv(&b, 0x02, ok, 4);
  if (service == 11 && q.msg == 0x2f) {                         // UIM Get Card Status: secondary subscription has a ready USIM
    static const uint8_t cs[] = { 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0xff, 0xff, 1, 1, 0, 0, 0, 0, 1, 2, 7, 0, 0, 0, 0, 0, 0, 3, 3, 10, 0, 0, 0 };
    qmi_tlv(&b, 0x10, cs, sizeof cs);
  }
  if (service == 11 && q.msg == 0x47) {                         // UIM Get Slots Status: slot 1 present (synthetic test ICCID), slot 2 absent
    static const uint8_t ss[] = {
      2,
      2, 0, 0, 0,  1, 0, 0, 0,  1,  10, 0x98, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0,
      1, 0, 0, 0,  0, 0, 0, 0,  0,  0,
    };
    qmi_tlv(&b, 0x10, ss, sizeof ss);
    // Optional slot information and synthetic eUICC identity on slot 2.
    static const uint8_t info[] = { 2, 2,0,0,0, 1,1,0x3b,0, 2,0,0,0, 0,0,1 };
    static const uint8_t eids[] = { 2, 0, 16, 0x89,0x12,0x34,0x56, 0,0,0,0, 0,0,0,0, 0,0,0,1 };
    qmi_tlv(&b, 0x11, info, sizeof info);
    qmi_tlv(&b, 0x12, eids, sizeof eids);
  }
  if (service == 11 && q.msg == 0x42) {                         // UIM Open Logical Channel
    __atomic_fetch_add(&sim_uim_open_count, 1, __ATOMIC_RELAXED);
    qmi_tlv_u8(&b, 0x10, 1);
  }
  if (service == 11 && q.msg == 0x3f) {                         // UIM Logical Channel (open or close)
    size_t tl = 0;
    if (qmi_find(&q, 0x11, &tl)) {
      __atomic_fetch_add(&sim_uim_close_count, 1, __ATOMIC_RELAXED);
    } else if (qmi_find(&q, 0x10, &tl)) {
      __atomic_fetch_add(&sim_uim_open_count, 1, __ATOMIC_RELAXED);
      qmi_tlv_u8(&b, 0x10, 1);
    }
  }
  if (service == 11 && q.msg == 0x3b) {                         // UIM Send APDU (read-only ES10c test replies)
    size_t al = 0;
    const uint8_t *av = qmi_find(&q, 0x02, &al);
    size_t apdu_len = (av && al >= 2) ? (size_t)(av[0] | (av[1] << 8)) : 0;
    const uint8_t *apdu = (av && al >= 2 + apdu_len) ? av + 2 : NULL;
    if (apdu && apdu_len >= 8 && apdu[1] == 0xe2 && apdu[5] == 0xbf && apdu[6] == 0x3e) {
      // Synthetic GetEuiccData (GetEID): 23-byte payload + 2-byte length prefix.
      static const uint8_t eid[] = {
        23, 0, 0xbf, 0x3e, 0x12, 0x5a, 0x10,
        0x89, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x90, 0x00
      };
      qmi_tlv(&b, 0x10, eid, sizeof eid);
    } else if (apdu && apdu_len >= 8 && apdu[1] == 0xe2 && apdu[5] == 0xbf && apdu[6] == 0x2d) {
      // Synthetic GetProfilesInfo: 1 enabled profile + SW=9000.
      static const uint8_t prof[] = {
        13, 0, 0xbf, 0x2d, 0x08, 0xa0, 0x06, 0xe3, 0x04, 0x9f, 0x70, 0x01, 0x01, 0x90, 0x00
      };
      qmi_tlv(&b, 0x10, prof, sizeof prof);
    } else {
      static const uint8_t sw_ok[] = { 2, 0, 0x90, 0x00 };
      qmi_tlv(&b, 0x10, sw_ok, sizeof sw_ok);
    }
  }
  if (service == 2 && q.msg == 0x23) qmi_tlv(&b, 0x01, "OneiOS-sim", 10);   // DMS Get Revision
  if (service == 2 && q.msg == 0x25) {                          // DMS Get Device Serial Numbers (3GPP TS 23.003 test TAC)
    qmi_tlv(&b, 0x11, "004999010640000", 15);
    qmi_tlv(&b, 0x12, "00499901064000", 14);
    qmi_tlv(&b, 0x13, "14", 2);
  }
  if (service == 2 && q.msg == 0x2d) qmi_tlv_u8(&b, 0x01, 0);               // DMS Get Operating Mode: online
  if (service == 3 && q.msg == 0x24) {                          // NAS Get Serving System: registered LTE on test PLMN 001-01
    static const uint8_t ss[] = { 1, 1, 1, 2, 1, 8 };
    static const uint8_t plmn[] = { 1, 0, 1, 0, 10, 'O', 'n', 'e', 'i', 'O', 'S', '-', 's', 'i', 'm' };
    qmi_tlv(&b, 0x01, ss, sizeof ss);
    qmi_tlv(&b, 0x12, plmn, sizeof plmn);
  }
  if (service == 3 && q.msg == 0x4f) {                          // NAS Get Signal Info: LTE (-75 dBm RSSI, -95 dBm RSRP)
    static const uint8_t lte[] = { (uint8_t)-75, (uint8_t)-10, 0xa1, 0xff, 150, 0 };
    qmi_tlv(&b, 0x14, lte, sizeof lte);
  }
  if (service == 1 && q.msg == 0x20) qmi_tlv_u32(&b, 0x01, 1);  // WDS Start Network Interface: handle 1
  if (service == 1 && q.msg == 0x22) qmi_tlv_u8(&b, 0x01, 2);   // WDS Get Packet Service Status: connected
  qmi_msg_end(&b);
  put(s, 0, port, b.data, b.size);
  return (int)length;
}

static int sim_recv(qmi_transport *t, void *buf, size_t cap, uint32_t *node, uint32_t *port, int timeout_ms)
{
  sim_t *s = (sim_t *)t;
  struct pollfd p = { .fd = s->fd[0], .events = POLLIN };
  int rc = poll(&p, 1, timeout_ms);
  if (rc < 0) return -errno;
  if (!rc) return -ETIMEDOUT;
  uint8_t frame[QMI_BUF + 8];
  ssize_t n = read(s->fd[0], frame, sizeof frame);
  if (n < 8) return n < 0 ? -errno : -EIO;
  *node = r32(frame); *port = r32(frame + 4);
  size_t len = (size_t)n - 8 > cap ? cap : (size_t)n - 8;
  memcpy(buf, frame + 8, len);
  return (int)len;
}
static int sim_local(qmi_transport *t, uint32_t *node, uint32_t *port) { (void)t; *node = 1; *port = 0x4000; return 0; }
static int sim_fd(qmi_transport *t) { return ((sim_t *)t)->fd[0]; }
static void sim_close(qmi_transport *t) { sim_t *s = (sim_t *)t; close(s->fd[0]); close(s->fd[1]); free(s); }

qmi_transport *br_bb_sim_open(void *ctx)
{
  (void)ctx;
  sim_t *s = calloc(1, sizeof *s);
  if (!s) return NULL;
  if (socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, s->fd)) { free(s); return NULL; }
  s->t = (qmi_transport){ sim_send, sim_recv, sim_local, sim_fd, sim_close };
  return &s->t;
}
