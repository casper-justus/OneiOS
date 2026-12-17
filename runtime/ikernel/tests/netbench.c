// SPDX-License-Identifier: GPL-3.0-or-later
// Same program on Android and under iKernel. See docs/port-handoff/netbench.md.
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

enum { BLOCK = 64 * 1024, TOTAL = 64 * 1024 * 1024 };
static unsigned char payload[BLOCK], buffer[BLOCK];
static long long deadline;

static void fail(const char *operation)
{
    fprintf(stderr, "netbench failed op=%s errno=%d\n", operation, errno);
    exit(1);
}

static long long now_ns(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) < 0)
        fail("clock_gettime");
    return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static int remaining_ms(void)
{
    long long left = deadline - now_ns();
    if (left <= 0) {
        errno = ETIMEDOUT;
        fail("deadline");
    }
    return (int)((left + 999999) / 1000000);
}

static void wait_ready(int fd, short events)
{
    struct pollfd pfd = { .fd = fd, .events = events };
    int n;
    do {
        n = poll(&pfd, 1, remaining_ms());
    } while (n < 0 && errno == EINTR);
    if (n <= 0) {
        if (n == 0)
            errno = ETIMEDOUT;
        fail("poll");
    }
    // A pending error or hangup is reported by SO_ERROR or the next I/O.
}

static int nonblocking(int fd)
{
    if (fd < 0)
        fail("socket");
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0)
        fail("nonblocking");
    return fd;
}

static int connect_pair(int rx)
{
    int listener = nonblocking(socket(AF_INET, SOCK_STREAM, 0));
    struct sockaddr_in addr = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
#ifdef __APPLE__
    addr.sin_len = sizeof(addr);
#endif
    socklen_t len = sizeof(addr);
    if (bind(listener, (struct sockaddr *)&addr, len) < 0 || listen(listener, 1) < 0)
        fail("listen");
    if (getsockname(listener, (struct sockaddr *)&addr, &len) < 0)
        fail("listener-address");
    if (addr.sin_family != AF_INET || addr.sin_addr.s_addr != htonl(INADDR_LOOPBACK) || !addr.sin_port) {
        errno = EINVAL;
        fail("loopback");
    }
    if (connect(rx, (struct sockaddr *)&addr, len) < 0) {
        if (errno != EINPROGRESS)
            fail("connect");
        wait_ready(rx, POLLOUT);
        int error = 0;
        socklen_t size = sizeof(error);
        if (getsockopt(rx, SOL_SOCKET, SO_ERROR, &error, &size) < 0)
            fail("SO_ERROR");
        if (error) {
            errno = error;
            fail("connect");
        }
    }

    // Reject any other local client that raced our connect.
    struct sockaddr_in peer;
    wait_ready(listener, POLLIN);
    len = sizeof(peer);
    int tx = accept(listener, (struct sockaddr *)&peer, &len);
    if (tx < 0)
        fail("accept");
    close(listener);
    len = sizeof(addr);
    if (getsockname(rx, (struct sockaddr *)&addr, &len) < 0)
        fail("client-address");
    if (peer.sin_family != AF_INET || peer.sin_addr.s_addr != htonl(INADDR_LOOPBACK) ||
        peer.sin_port != addr.sin_port) {
        errno = EINVAL;
        fail("peer");
    }
    return nonblocking(tx);
}

static int retry(int fd, short event)
{
    if (errno == EINTR)
        return 1;
    if (errno != EAGAIN && errno != EWOULDBLOCK)
        return 0;
    wait_ready(fd, event);
    return 1;
}

int main(int argc, char **argv)
{
    size_t chunk = 16384;
    if (argc == 2 && strcmp(argv[1], "65536") == 0)
        chunk = 65536;
    else if (argc > 2 || (argc == 2 && strcmp(argv[1], "16384") != 0)) {
        fprintf(stderr, "usage: netbench [16384|65536]\n");
        return 2;
    }

    deadline = now_ns() + 15000000000LL;
    int rx = nonblocking(socket(AF_INET, SOCK_STREAM, 0));
    int tx = connect_pair(rx);
    memset(payload, 0x5a, sizeof(payload));
    memset(buffer, 0, sizeof(buffer));
    struct iovec iov = { .iov_base = buffer, .iov_len = chunk };
    struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1 };
    size_t sent = 0, received = 0, sends = 0, receives = 0;
    long long start = now_ns();
    // Drain each successful send before sending again. Neither side can
    // block waiting for this same thread to empty a full socket buffer.
    while (received < TOTAL) {
        remaining_ms();
        size_t left = TOTAL - sent;
        ssize_t n = send(tx, payload, left < BLOCK ? left : BLOCK, 0);
        if (n < 0 && retry(tx, POLLOUT))
            continue;
        if (n <= 0) {
            if (!n)
                errno = EIO;
            fail("send");
        }
        sent += (size_t)n;
        sends++;
        while (received < sent) {
            n = recvmsg(rx, &msg, 0);
            if (n < 0 && retry(rx, POLLIN)) {
                remaining_ms();
                continue;
            }
            if (n <= 0) {
                if (!n)
                    errno = ECONNRESET;
                fail("recvmsg");
            }
            received += (size_t)n;
            receives++;
        }
    }
    long long end = now_ns();
    close(tx);
    close(rx);
    if (end >= deadline || end <= start || received != TOTAL) {
        errno = end >= deadline ? ETIMEDOUT : EIO;
        fail("transfer");
    }
    long long elapsed = end - start;
    printf("netbench bytes=%zu elapsed_ns=%lld mbps=%.3f recv_size=%zu recv_calls=%zu send_calls=%zu\n",
           received, elapsed, received * 8000.0 / (double)elapsed, chunk, receives, sends);
    return 0;
}
