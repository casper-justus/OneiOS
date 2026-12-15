// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise the positional I/O and timed waits used by MediaToolbox's disk cache.
// The Linux build exercises the same sequence through the host's POSIX ABI.
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif
#include <aio.h>
#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

// Fig keeps client state immediately after each Darwin control block.
struct request {
    struct aiocb cb;
    unsigned char client[32];
};

#ifdef __APPLE__
_Static_assert(sizeof(struct aiocb) == 80 && offsetof(struct request, client) == 80, "user64_aiocb");
_Static_assert(offsetof(struct aiocb, aio_fildes) == 0 && offsetof(struct aiocb, aio_offset) == 8 &&
               offsetof(struct aiocb, aio_buf) == 16 && offsetof(struct aiocb, aio_nbytes) == 24 &&
               offsetof(struct aiocb, aio_reqprio) == 32 && offsetof(struct aiocb, aio_sigevent) == 40 &&
               offsetof(struct aiocb, aio_lio_opcode) == 72, "Darwin AIO field offsets");
_Static_assert(SIGEV_NONE == 0 && AIO_ALLDONE == 1 && AIO_CANCELED == 2 && AIO_NOTCANCELED == 4,
               "Darwin AIO constants");
#endif

enum { BLOCK = 16384, PAD = 17 };
enum operation { WRITE_BLOCKS, READ_BLOCKS };
static unsigned char source[2][BLOCK], result[2][BLOCK + 2];
static struct request jobs[2];

static void fail(const char *stage, int code)
{
    fprintf(stderr, "aiocheck fail check=%s code=%d\n", stage, code);
    exit(1);
}

static void submit(int fd, int slot, enum operation op)
{
    // Reverse the two offsets on read so a sequential implementation cannot pass.
    int reading = op == READ_BLOCKS;
    int range = reading ? 1 - slot : slot;
    struct request *job = &jobs[slot];
    struct aiocb *cb = &job->cb;
    memset(cb, 0, sizeof *cb);
    memset(job->client, 0xa5, sizeof job->client);
    cb->aio_fildes = fd;
    cb->aio_offset = PAD + range * (BLOCK + PAD);
    cb->aio_buf = reading ? &result[range][1] : source[range];
    cb->aio_nbytes = BLOCK;
    cb->aio_sigevent.sigev_notify = SIGEV_NONE;
    if ((reading ? aio_read(cb) : aio_write(cb)) != 0)
        fail(reading ? "submit_read" : "submit_write", errno);
}

static int pending(const struct aiocb *cb, enum operation op)
{
    int status = aio_error(cb);
    if (status != 0 && status != EINPROGRESS)
        fail(op == READ_BLOCKS ? "read_status" : "write_status", status < 0 ? errno : status);
    return status == EINPROGRESS;
}

static void finish(struct request *job, enum operation op)
{
    struct aiocb *cb = &job->cb;
    const struct aiocb *one = cb;
    const struct timespec limit = {.tv_sec = 2};
    // A request that already completed in the multi-wait must wake immediately.
    if (aio_suspend(&one, 1, &limit) != 0)
        fail("suspend_one", errno);
    if (pending(cb, op))
        fail("early_wake", EINPROGRESS);
    int cancel = aio_cancel(cb->aio_fildes, cb);
    if (cancel != AIO_ALLDONE)
        fail("cancel_done", cancel < 0 ? errno : cancel);
    ssize_t n = aio_return(cb);
    if (n != BLOCK)
        fail(op == READ_BLOCKS ? "read_count" : "write_count", n < 0 ? errno : EIO);
    for (size_t i = 0; i < sizeof job->client; i++)
        if (job->client[i] != 0xa5)
            fail("client_state", EIO);
}

static void transfer(int fd, enum operation op)
{
    submit(fd, 0, op);
    submit(fd, 1, op);
    const struct aiocb *list[] = {&jobs[0].cb, NULL, &jobs[1].cb};
    const struct timespec interval = {.tv_nsec = 10000000};
    // A busy filesystem can legitimately take longer than Fig's 10 ms interval.
    int ready = aio_suspend(list, 3, &interval) == 0;
    if (!ready && errno != EAGAIN && errno != EINTR)
        fail("suspend_multi", errno);
    int first = pending(list[0], op), second = pending(list[2], op);
    if (ready && first && second)
        fail("early_wake", EINPROGRESS);
    finish(&jobs[0], op);
    finish(&jobs[1], op);
}

int main(void)
{
#ifdef __APPLE__
    char path[] = "/private/var/tmp/aiocheck.XXXXXX";
#else
    char path[] = "/tmp/aiocheck.XXXXXX";
#endif
    int fd = mkstemp(path);
    if (fd < 0)
        fail("create", errno);
    if (unlink(path) != 0)
        fail("unlink", errno);

    memset(source[0], 0x35, BLOCK);
    memset(source[1], 0xca, BLOCK);
    memset(result, 0x5a, sizeof result);
    transfer(fd, WRITE_BLOCKS);

    unsigned char gap[PAD], zero[PAD] = {0};
    ssize_t n = pread(fd, gap, sizeof gap, PAD + BLOCK);
    if (n != PAD || memcmp(gap, zero, PAD))
        fail("padding", n < 0 ? errno : EIO);
    transfer(fd, READ_BLOCKS);
    for (int i = 0; i < 2; i++) {
        if (result[i][0] != 0x5a || result[i][BLOCK + 1] != 0x5a)
            fail("read_bounds", EIO);
        if (memcmp(&result[i][1], source[i], BLOCK))
            fail("readback", EIO);
    }
    if (close(fd) != 0)
        fail("close", errno);
    puts("aiocheck ok writes=2 reads=2 wait_ms=10 reuse=2");
    return 0;
}
