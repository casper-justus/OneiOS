// SPDX-License-Identifier: BSD-2-Clause-Patent
// Portable Mach-O inspection, ad-hoc code signing (v0x20400, 4 KiB pages),
// TrustCache v2 serialization, and persistent hash-list management.

#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif

#include "oneios_codesign_core.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#ifdef __APPLE__
#include <CommonCrypto/CommonDigest.h>
#endif

// ---------------------------------------------------------------------------
// Mach-O and CodeSignature constants
// ---------------------------------------------------------------------------

#define MH_MAGIC_32 0xFEEDFACEU
#define MH_CIGAM_32 0xCEFAEDFEU
#define MH_MAGIC_64 0xFEEDFACFU
#define MH_CIGAM_64 0xCFFAEDFEU
#define FAT_MAGIC 0xCAFEBABEU
#define FAT_MAGIC_64 0xCAFEBABFU

#define CPU_TYPE_ARM64 0x0100000CU
#define CPU_SUBTYPE_MASK 0x00FFFFFFU
#define CPU_SUBTYPE_ARM64E 2U

#define MH_EXECUTE 2U

#define LC_SEGMENT_64 0x19U
#define LC_CODE_SIGNATURE 0x1DU
#define LC_ENCRYPTION_INFO 0x21U
#define LC_ENCRYPTION_INFO_64 0x2CU

#define CSMAGIC_EMBEDDED_SIGNATURE 0xFADE0CC0U
#define CSMAGIC_CODEDIRECTORY 0xFADE0C02U
#define CSMAGIC_REQUIREMENTS 0xFADE0C01U
#define CSMAGIC_EMBEDDED_ENTITLEMENTS 0xFADE7171U
#define CSMAGIC_EMBEDDED_DER_ENTITLEMENTS 0xFADE7172U
#define CSMAGIC_BLOBWRAPPER 0xFADE0B01U

#define CSSLOT_CODEDIRECTORY 0U
#define CSSLOT_INFOSLOT 1U
#define CSSLOT_REQUIREMENTS 2U
#define CSSLOT_RESOURCEDIR 3U
#define CSSLOT_ENTITLEMENTS 5U
#define CSSLOT_DER_ENTITLEMENTS 7U
#define CSSLOT_SIGNATURESLOT 0x10000U

#define CS_ADHOC 0x00000002U
#define CS_SUPPORTSEXECSEG 0x00020400U
#define CS_HASHTYPE_SHA256 2U
#define CS_PAGE_SHIFT 12U
#define CS_PAGE_SIZE (1U << CS_PAGE_SHIFT)
#define CS_CD_HEADER_SIZE 88U
#define CS_EXECSEG_MAIN_BINARY 0x1ULL

#define ARM64_VM_PAGE_SIZE 0x4000ULL
#define MAX_FAT_ARCHS 32U
#define MAX_MACHO_HEADER_SCAN (16U * 1024U * 1024U)
#define MAX_MACHO_FILE_SIZE (1024ULL * 1024ULL * 1024ULL)

// ---------------------------------------------------------------------------
// Endian-safe unaligned load/store helpers
// ---------------------------------------------------------------------------

static uint32_t read_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static uint64_t read_le64(const uint8_t *p) {
    return (uint64_t)read_le32(p) | ((uint64_t)read_le32(p + 4) << 32);
}

static uint32_t read_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) | ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static uint64_t read_be64(const uint8_t *p) {
    return ((uint64_t)read_be32(p) << 32) | (uint64_t)read_be32(p + 4);
}

static void write_le32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xFFU);
    p[1] = (uint8_t)((v >> 8) & 0xFFU);
    p[2] = (uint8_t)((v >> 16) & 0xFFU);
    p[3] = (uint8_t)((v >> 24) & 0xFFU);
}

static void write_le64(uint8_t *p, uint64_t v) {
    write_le32(p, (uint32_t)(v & 0xFFFFFFFFULL));
    write_le32(p + 4, (uint32_t)(v >> 32));
}

static void write_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)((v >> 24) & 0xFFU);
    p[1] = (uint8_t)((v >> 16) & 0xFFU);
    p[2] = (uint8_t)((v >> 8) & 0xFFU);
    p[3] = (uint8_t)(v & 0xFFU);
}

static void write_be64(uint8_t *p, uint64_t v) {
    write_be32(p, (uint32_t)(v >> 32));
    write_be32(p + 4, (uint32_t)(v & 0xFFFFFFFFULL));
}

static uint64_t align_up_u64(uint64_t v, uint64_t align) {
    return (v + align - 1ULL) & ~(align - 1ULL);
}

// ---------------------------------------------------------------------------
// Portable SHA-1 and SHA-256
// ---------------------------------------------------------------------------

#ifdef __APPLE__

typedef CC_SHA1_CTX oneios_sha1_ctx;
typedef CC_SHA256_CTX oneios_sha256_ctx;

static void sha1_init(oneios_sha1_ctx *ctx) {
    CC_SHA1_Init(ctx);
}

static void sha1_update(oneios_sha1_ctx *ctx, const uint8_t *data, size_t len) {
    while (len > 0) {
        CC_LONG chunk = len > 0x40000000U ? 0x40000000U : (CC_LONG)len;
        CC_SHA1_Update(ctx, data, chunk);
        data += chunk;
        len -= chunk;
    }
}

static void sha1_final(oneios_sha1_ctx *ctx, uint8_t out[ONEIOS_SHA1_LEN]) {
    CC_SHA1_Final(out, ctx);
}

static void sha256_init(oneios_sha256_ctx *ctx) {
    CC_SHA256_Init(ctx);
}

static void sha256_update(oneios_sha256_ctx *ctx, const uint8_t *data, size_t len) {
    while (len > 0) {
        CC_LONG chunk = len > 0x40000000U ? 0x40000000U : (CC_LONG)len;
        CC_SHA256_Update(ctx, data, chunk);
        data += chunk;
        len -= chunk;
    }
}

static void sha256_final(oneios_sha256_ctx *ctx, uint8_t out[ONEIOS_SHA256_LEN]) {
    CC_SHA256_Final(out, ctx);
}

#else

static inline uint32_t rotl32(uint32_t x, unsigned n) {
    return (x << n) | (x >> (32U - n));
}

static inline uint32_t rotr32(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32U - n));
}

typedef struct {
    uint32_t state[5];
    uint64_t total_len;
    uint8_t buf[64];
    size_t buf_len;
} oneios_sha1_ctx;

static void sha1_transform(uint32_t state[5], const uint8_t block[64]) {
    uint32_t w[80];
    for (int i = 0; i < 16; i++) {
        w[i] = read_be32(block + (size_t)i * 4U);
    }
    for (int i = 16; i < 80; i++) {
        w[i] = rotl32(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
    }
    uint32_t a = state[0], b = state[1], c = state[2], d = state[3], e = state[4];
    for (int i = 0; i < 80; i++) {
        uint32_t f, k;
        if (i < 20) {
            f = (b & c) | ((~b) & d);
            k = 0x5A827999U;
        } else if (i < 40) {
            f = b ^ c ^ d;
            k = 0x6ED9EBA1U;
        } else if (i < 60) {
            f = (b & c) | (b & d) | (c & d);
            k = 0x8F1BBCDCU;
        } else {
            f = b ^ c ^ d;
            k = 0xCA62C1D6U;
        }
        uint32_t temp = rotl32(a, 5) + f + e + k + w[i];
        e = d;
        d = c;
        c = rotl32(b, 30);
        b = a;
        a = temp;
    }
    state[0] += a;
    state[1] += b;
    state[2] += c;
    state[3] += d;
    state[4] += e;
}

static void sha1_init(oneios_sha1_ctx *ctx) {
    ctx->state[0] = 0x67452301U;
    ctx->state[1] = 0xEFCDAB89U;
    ctx->state[2] = 0x98BADCFEU;
    ctx->state[3] = 0x10325476U;
    ctx->state[4] = 0xC3D2E1F0U;
    ctx->total_len = 0;
    ctx->buf_len = 0;
}

static void sha1_update(oneios_sha1_ctx *ctx, const uint8_t *data, size_t len) {
    ctx->total_len += (uint64_t)len;
    if (ctx->buf_len > 0) {
        size_t take = 64U - ctx->buf_len;
        if (take > len) {
            take = len;
        }
        memcpy(ctx->buf + ctx->buf_len, data, take);
        ctx->buf_len += take;
        data += take;
        len -= take;
        if (ctx->buf_len == 64U) {
            sha1_transform(ctx->state, ctx->buf);
            ctx->buf_len = 0;
        }
    }
    while (len >= 64U) {
        sha1_transform(ctx->state, data);
        data += 64U;
        len -= 64U;
    }
    if (len > 0) {
        memcpy(ctx->buf, data, len);
        ctx->buf_len = len;
    }
}

static void sha1_final(oneios_sha1_ctx *ctx, uint8_t out[ONEIOS_SHA1_LEN]) {
    uint64_t bits = ctx->total_len * 8ULL;
    ctx->buf[ctx->buf_len++] = 0x80U;
    if (ctx->buf_len > 56U) {
        memset(ctx->buf + ctx->buf_len, 0, 64U - ctx->buf_len);
        sha1_transform(ctx->state, ctx->buf);
        ctx->buf_len = 0;
    }
    memset(ctx->buf + ctx->buf_len, 0, 56U - ctx->buf_len);
    write_be64(ctx->buf + 56, bits);
    sha1_transform(ctx->state, ctx->buf);
    for (int i = 0; i < 5; i++) {
        write_be32(out + (size_t)i * 4U, ctx->state[i]);
    }
}

typedef struct {
    uint32_t state[8];
    uint64_t total_len;
    uint8_t buf[64];
    size_t buf_len;
} oneios_sha256_ctx;

static const uint32_t k_sha256[64] = {
    0x428a2f98U, 0x71374491U, 0xb5c0fbcfU, 0xe9b5dba5U, 0x3956c25bU, 0x59f111f1U, 0x923f82a4U, 0xab1c5ed5U,
    0xd807aa98U, 0x12835b01U, 0x243185beU, 0x550c7dc3U, 0x72be5d74U, 0x80deb1feU, 0x9bdc06a7U, 0xc19bf174U,
    0xe49b69c1U, 0xefbe4786U, 0x0fc19dc6U, 0x240ca1ccU, 0x2de92c6fU, 0x4a7484aaU, 0x5cb0a9dcU, 0x76f988daU,
    0x983e5152U, 0xa831c66dU, 0xb00327c8U, 0xbf597fc7U, 0xc6e00bf3U, 0xd5a79147U, 0x06ca6351U, 0x14292967U,
    0x27b70a85U, 0x2e1b2138U, 0x4d2c6dfcU, 0x53380d13U, 0x650a7354U, 0x766a0abbU, 0x81c2c92eU, 0x92722c85U,
    0xa2bfe8a1U, 0xa81a664bU, 0xc24b8b70U, 0xc76c51a3U, 0xd192e819U, 0xd6990624U, 0xf40e3585U, 0x106aa070U,
    0x19a4c116U, 0x1e376c08U, 0x2748774cU, 0x34b0bcb5U, 0x391c0cb3U, 0x4ed8aa4aU, 0x5b9cca4fU, 0x682e6ff3U,
    0x748f82eeU, 0x78a5636fU, 0x84c87814U, 0x8cc70208U, 0x90befffaU, 0xa4506cebU, 0xbef9a3f7U, 0xc67178f2U,
};

static void sha256_transform(uint32_t state[8], const uint8_t block[64]) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++) {
        w[i] = read_be32(block + (size_t)i * 4U);
    }
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = state[0], b = state[1], c = state[2], d = state[3];
    uint32_t e = state[4], f = state[5], g = state[6], h = state[7];
    for (int i = 0; i < 64; i++) {
        uint32_t s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t temp1 = h + s1 + ch + k_sha256[i] + w[i];
        uint32_t s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t temp2 = s0 + maj;

        h = g;
        g = f;
        f = e;
        e = d + temp1;
        d = c;
        c = b;
        b = a;
        a = temp1 + temp2;
    }
    state[0] += a;
    state[1] += b;
    state[2] += c;
    state[3] += d;
    state[4] += e;
    state[5] += f;
    state[6] += g;
    state[7] += h;
}

static void sha256_init(oneios_sha256_ctx *ctx) {
    ctx->state[0] = 0x6a09e667U;
    ctx->state[1] = 0xbb67ae85U;
    ctx->state[2] = 0x3c6ef372U;
    ctx->state[3] = 0xa54ff53aU;
    ctx->state[4] = 0x510e527fU;
    ctx->state[5] = 0x9b05688cU;
    ctx->state[6] = 0x1f83d9abU;
    ctx->state[7] = 0x5be0cd19U;
    ctx->total_len = 0;
    ctx->buf_len = 0;
}

static void sha256_update(oneios_sha256_ctx *ctx, const uint8_t *data, size_t len) {
    ctx->total_len += (uint64_t)len;
    if (ctx->buf_len > 0) {
        size_t take = 64U - ctx->buf_len;
        if (take > len) {
            take = len;
        }
        memcpy(ctx->buf + ctx->buf_len, data, take);
        ctx->buf_len += take;
        data += take;
        len -= take;
        if (ctx->buf_len == 64U) {
            sha256_transform(ctx->state, ctx->buf);
            ctx->buf_len = 0;
        }
    }
    while (len >= 64U) {
        sha256_transform(ctx->state, data);
        data += 64U;
        len -= 64U;
    }
    if (len > 0) {
        memcpy(ctx->buf, data, len);
        ctx->buf_len = len;
    }
}

static void sha256_final(oneios_sha256_ctx *ctx, uint8_t out[ONEIOS_SHA256_LEN]) {
    uint64_t bits = ctx->total_len * 8ULL;
    ctx->buf[ctx->buf_len++] = 0x80U;
    if (ctx->buf_len > 56U) {
        memset(ctx->buf + ctx->buf_len, 0, 64U - ctx->buf_len);
        sha256_transform(ctx->state, ctx->buf);
        ctx->buf_len = 0;
    }
    memset(ctx->buf + ctx->buf_len, 0, 56U - ctx->buf_len);
    write_be64(ctx->buf + 56, bits);
    sha256_transform(ctx->state, ctx->buf);
    for (int i = 0; i < 8; i++) {
        write_be32(out + (size_t)i * 4U, ctx->state[i]);
    }
}

#endif // __APPLE__

void oneios_sha1(const uint8_t *data, size_t len, uint8_t out[ONEIOS_SHA1_LEN]) {
    oneios_sha1_ctx ctx;
    sha1_init(&ctx);
    if (len > 0 && data != NULL) {
        sha1_update(&ctx, data, len);
    }
    sha1_final(&ctx, out);
}

void oneios_sha256(const uint8_t *data, size_t len, uint8_t out[ONEIOS_SHA256_LEN]) {
    oneios_sha256_ctx ctx;
    sha256_init(&ctx);
    if (len > 0 && data != NULL) {
        sha256_update(&ctx, data, len);
    }
    sha256_final(&ctx, out);
}

int oneios_sha1_file(const char *path, uint8_t out[ONEIOS_SHA1_LEN]) {
    if (!path || !out) {
        return -1;
    }
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    oneios_sha1_ctx ctx;
    sha1_init(&ctx);
    uint8_t buf[65536];
    for (;;) {
        ssize_t r = read(fd, buf, sizeof(buf));
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(fd);
            return -1;
        }
        if (r == 0) {
            break;
        }
        sha1_update(&ctx, buf, (size_t)r);
    }
    close(fd);
    sha1_final(&ctx, out);
    return 0;
}

int oneios_sha256_file(const char *path, uint8_t out[ONEIOS_SHA256_LEN]) {
    if (!path || !out) {
        return -1;
    }
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    oneios_sha256_ctx ctx;
    sha256_init(&ctx);
    uint8_t buf[65536];
    for (;;) {
        ssize_t r = read(fd, buf, sizeof(buf));
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(fd);
            return -1;
        }
        if (r == 0) {
            break;
        }
        sha256_update(&ctx, buf, (size_t)r);
    }
    close(fd);
    sha256_final(&ctx, out);
    return 0;
}

// ---------------------------------------------------------------------------
// File I/O helpers (atomic fresh-vnode write)
// ---------------------------------------------------------------------------

static int pread_full(int fd, uint8_t *buf, size_t len, off_t off) {
    size_t done = 0;
    while (done < len) {
        ssize_t r = pread(fd, buf + done, len - done, off + (off_t)done);
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (r == 0) {
            return -1;
        }
        done += (size_t)r;
    }
    return 0;
}

static int write_full(int fd, const uint8_t *buf, size_t len) {
    size_t done = 0;
    while (done < len) {
        ssize_t w = write(fd, buf + done, len - done);
        if (w < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        done += (size_t)w;
    }
    return 0;
}

static int read_entire_file(const char *path, uint8_t **buf_out, size_t *len_out, mode_t *mode_out) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return -1;
    }
    if (st.st_size < 0 || (uint64_t)st.st_size > MAX_MACHO_FILE_SIZE) {
        close(fd);
        return -1;
    }
    size_t size = (size_t)st.st_size;
    uint8_t *buf = (uint8_t *)malloc(size > 0 ? size : 1U);
    if (!buf) {
        close(fd);
        return -1;
    }
    if (size > 0 && pread_full(fd, buf, size, 0) != 0) {
        free(buf);
        close(fd);
        return -1;
    }
    close(fd);
    *buf_out = buf;
    *len_out = size;
    if (mode_out) {
        *mode_out = st.st_mode & 07777;
    }
    return 0;
}

// Writes data to a fresh vnode (<path><suffix>) with preserved mode and atomically
// renames onto path so XNU never hits stale cached cs_blobs.
static int write_atomic_fresh_vnode(const char *path,
                                    const char *suffix,
                                    const uint8_t *data,
                                    size_t len,
                                    mode_t mode) {
    size_t path_len = strlen(path);
    size_t suf_len = strlen(suffix);
    char *tmp = (char *)malloc(path_len + suf_len + 32U);
    if (!tmp) {
        return -1;
    }
    snprintf(tmp, path_len + suf_len + 32U, "%s%s", path, suffix);
    unlink(tmp);
    int fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600);
    if (fd < 0) {
        // Fallback with pid suffix in case a stale temp existed concurrently.
        snprintf(tmp, path_len + suf_len + 32U, "%s%s.%ld", path, suffix, (long)getpid());
        unlink(tmp);
        fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600);
        if (fd < 0) {
            free(tmp);
            return -1;
        }
    }
    if (len > 0 && write_full(fd, data, len) != 0) {
        close(fd);
        unlink(tmp);
        free(tmp);
        return -1;
    }
    if (fchmod(fd, mode) != 0) {
        close(fd);
        unlink(tmp);
        free(tmp);
        return -1;
    }
    if (close(fd) != 0) {
        unlink(tmp);
        free(tmp);
        return -1;
    }
    if (rename(tmp, path) != 0) {
        unlink(tmp);
        free(tmp);
        return -1;
    }
    free(tmp);
    return 0;
}

// ---------------------------------------------------------------------------
// Read-only Mach-O inspection
// ---------------------------------------------------------------------------

static int is_thin_macho_magic(uint32_t le_magic) {
    return le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC_32 || le_magic == MH_CIGAM_64 || le_magic == MH_CIGAM_32;
}

static int inspect_thin64_fd(int fd, uint64_t slice_off, uint64_t slice_size, uint32_t *max_cryptid_out) {
    if (slice_size < 32ULL) {
        return -1;
    }
    uint8_t hdr[32];
    if (pread_full(fd, hdr, sizeof(hdr), (off_t)slice_off) != 0) {
        return -1;
    }
    if (read_le32(hdr) != MH_MAGIC_64) {
        return 0;
    }
    uint32_t ncmds = read_le32(hdr + 16);
    uint32_t sizeofcmds = read_le32(hdr + 20);
    if (sizeofcmds > MAX_MACHO_HEADER_SCAN || 32ULL + (uint64_t)sizeofcmds > slice_size) {
        return -1;
    }
    uint8_t *cmds = (uint8_t *)malloc(sizeofcmds > 0 ? sizeofcmds : 1U);
    if (!cmds) {
        return -1;
    }
    if (sizeofcmds > 0 && pread_full(fd, cmds, sizeofcmds, (off_t)(slice_off + 32ULL)) != 0) {
        free(cmds);
        return -1;
    }
    uint32_t max_cid = 0;
    size_t pos = 0;
    for (uint32_t i = 0; i < ncmds; i++) {
        if (pos + 8U > sizeofcmds) {
            break;
        }
        uint32_t cmd = read_le32(cmds + pos);
        uint32_t cmdsize = read_le32(cmds + pos + 4);
        if (cmdsize < 8U || pos + cmdsize > sizeofcmds) {
            break;
        }
        if ((cmd == LC_ENCRYPTION_INFO_64 && cmdsize >= 24U) || (cmd == LC_ENCRYPTION_INFO && cmdsize >= 20U)) {
            uint32_t cryptid = read_le32(cmds + pos + 16);
            if (cryptid > max_cid) {
                max_cid = cryptid;
            }
        }
        pos += cmdsize;
    }
    free(cmds);
    if (max_cid > *max_cryptid_out) {
        *max_cryptid_out = max_cid;
    }
    return 0;
}

int oneios_macho_inspect(const char *path, int *is_macho_out, uint32_t *max_cryptid_out) {
    if (!path || !is_macho_out || !max_cryptid_out) {
        return -1;
    }
    *is_macho_out = 0;
    *max_cryptid_out = 0;

    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return -1;
    }
    if (st.st_size < 32) {
        close(fd);
        return 0;
    }
    uint64_t file_size = (uint64_t)st.st_size;
    uint8_t head[8];
    if (pread_full(fd, head, sizeof(head), 0) != 0) {
        close(fd);
        return -1;
    }
    uint32_t le = read_le32(head);
    uint32_t be = read_be32(head);

    if (le == MH_MAGIC_64) {
        uint32_t max_cid = 0;
        if (inspect_thin64_fd(fd, 0, file_size, &max_cid) != 0) {
            close(fd);
            return -1;
        }
        close(fd);
        *is_macho_out = 1;
        *max_cryptid_out = max_cid;
        return 0;
    }

    if (be == FAT_MAGIC || be == FAT_MAGIC_64) {
        uint32_t nfat = read_be32(head + 4);
        size_t entry_size = (be == FAT_MAGIC) ? 20U : 32U;
        if (nfat == 0 || nfat > MAX_FAT_ARCHS || 8ULL + (uint64_t)nfat * entry_size > file_size) {
            // Could be a Java .class file (0xCAFEBABE + major/minor version > 32).
            close(fd);
            return 0;
        }
        uint8_t table[MAX_FAT_ARCHS * 32U];
        if (pread_full(fd, table, (size_t)nfat * entry_size, 8) != 0) {
            close(fd);
            return -1;
        }
        int saw_macho_slice = 0;
        uint32_t max_cid = 0;
        for (uint32_t i = 0; i < nfat; i++) {
            const uint8_t *ent = table + (size_t)i * entry_size;
            uint32_t cpu = read_be32(ent);
            uint64_t off = (be == FAT_MAGIC) ? (uint64_t)read_be32(ent + 8) : read_be64(ent + 8);
            uint64_t sz = (be == FAT_MAGIC) ? (uint64_t)read_be32(ent + 12) : read_be64(ent + 16);
            if (off > file_size || sz > file_size - off || sz < 32ULL) {
                close(fd);
                return 0;
            }
            uint8_t smagic[4];
            if (pread_full(fd, smagic, 4, (off_t)off) != 0) {
                close(fd);
                return -1;
            }
            if (is_thin_macho_magic(read_le32(smagic))) {
                saw_macho_slice = 1;
            }
            if (cpu == CPU_TYPE_ARM64 && read_le32(smagic) == MH_MAGIC_64) {
                if (inspect_thin64_fd(fd, off, sz, &max_cid) != 0) {
                    close(fd);
                    return -1;
                }
            }
        }
        close(fd);
        if (!saw_macho_slice) {
            return 0;
        }
        *is_macho_out = 1;
        *max_cryptid_out = max_cid;
        return 0;
    }

    close(fd);
    return 0;
}

// ---------------------------------------------------------------------------
// Read-only CDHash extraction from signed Mach-O
// ---------------------------------------------------------------------------

static int extract_thin_cdhash(const uint8_t *slice, size_t slice_len, uint8_t cdhash_out[ONEIOS_CDHASH_LEN]) {
    if (slice_len < 32U || read_le32(slice) != MH_MAGIC_64) {
        return 0;
    }
    uint32_t ncmds = read_le32(slice + 16);
    uint32_t sizeofcmds = read_le32(slice + 20);
    if (32ULL + (uint64_t)sizeofcmds > slice_len) {
        return -1;
    }
    uint32_t sig_off = 0, sig_size = 0;
    int has_sig = 0;
    size_t pos = 32U;
    size_t end = 32U + (size_t)sizeofcmds;
    for (uint32_t i = 0; i < ncmds; i++) {
        if (pos + 8U > end) {
            break;
        }
        uint32_t cmd = read_le32(slice + pos);
        uint32_t cmdsize = read_le32(slice + pos + 4);
        if (cmdsize < 8U || pos + cmdsize > end) {
            break;
        }
        if (cmd == LC_CODE_SIGNATURE && cmdsize >= 16U) {
            sig_off = read_le32(slice + pos + 8);
            sig_size = read_le32(slice + pos + 12);
            has_sig = 1;
            break;
        }
        pos += cmdsize;
    }
    if (!has_sig || sig_size < 12U || (uint64_t)sig_off + (uint64_t)sig_size > slice_len) {
        return 0;
    }
    const uint8_t *sig = slice + sig_off;
    if (read_be32(sig) != CSMAGIC_EMBEDDED_SIGNATURE) {
        return 0;
    }
    uint32_t sb_len = read_be32(sig + 4);
    uint32_t count = read_be32(sig + 8);
    if (sb_len > sig_size || sb_len < 12U || count > 64U || 12U + count * 8U > sb_len) {
        return 0;
    }
    const uint8_t *best_cd = NULL;
    uint32_t best_cd_len = 0;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t boff = read_be32(sig + 12U + i * 8U + 4U);
        if (boff + 40U > sb_len) {
            continue;
        }
        if (read_be32(sig + boff) != CSMAGIC_CODEDIRECTORY) {
            continue;
        }
        uint32_t blen = read_be32(sig + boff + 4U);
        if (blen < 40U || boff + blen > sb_len) {
            continue;
        }
        uint8_t htype = sig[boff + 37U];
        if (htype == CS_HASHTYPE_SHA256) {
            best_cd = sig + boff;
            best_cd_len = blen;
            break;
        }
        if (!best_cd) {
            best_cd = sig + boff;
            best_cd_len = blen;
        }
    }
    if (!best_cd) {
        return 0;
    }
    uint8_t digest[ONEIOS_SHA256_LEN];
    oneios_sha256(best_cd, best_cd_len, digest);
    memcpy(cdhash_out, digest, ONEIOS_CDHASH_LEN);
    return 1;
}

int oneios_macho_get_cdhashes(const char *path,
                              uint8_t (*cdhashes_out)[ONEIOS_CDHASH_LEN],
                              size_t max_hashes,
                              size_t *count_out) {
    if (!path || !count_out) {
        return -1;
    }
    *count_out = 0;
    uint8_t *buf = NULL;
    size_t len = 0;
    if (read_entire_file(path, &buf, &len, NULL) != 0) {
        return -1;
    }
    if (len < 32U) {
        free(buf);
        return 0;
    }
    uint32_t le = read_le32(buf);
    uint32_t be = read_be32(buf);
    size_t found = 0;

    if (le == MH_MAGIC_64) {
        uint8_t h[ONEIOS_CDHASH_LEN];
        int rc = extract_thin_cdhash(buf, len, h);
        if (rc < 0) {
            free(buf);
            return -1;
        }
        if (rc == 1) {
            if (cdhashes_out && found < max_hashes) {
                memcpy(cdhashes_out[found], h, ONEIOS_CDHASH_LEN);
            }
            found++;
        }
    } else if (be == FAT_MAGIC || be == FAT_MAGIC_64) {
        uint32_t nfat = read_be32(buf + 4);
        size_t entry_size = (be == FAT_MAGIC) ? 20U : 32U;
        if (nfat > 0 && nfat <= MAX_FAT_ARCHS && 8ULL + (uint64_t)nfat * entry_size <= len) {
            for (uint32_t i = 0; i < nfat; i++) {
                const uint8_t *ent = buf + 8U + (size_t)i * entry_size;
                uint32_t cpu = read_be32(ent);
                uint64_t off = (be == FAT_MAGIC) ? (uint64_t)read_be32(ent + 8) : read_be64(ent + 8);
                uint64_t sz = (be == FAT_MAGIC) ? (uint64_t)read_be32(ent + 12) : read_be64(ent + 16);
                if (cpu != CPU_TYPE_ARM64 || off > len || sz > len - off) {
                    continue;
                }
                uint8_t h[ONEIOS_CDHASH_LEN];
                int rc = extract_thin_cdhash(buf + off, (size_t)sz, h);
                if (rc < 0) {
                    free(buf);
                    return -1;
                }
                if (rc == 1) {
                    if (cdhashes_out && found < max_hashes) {
                        memcpy(cdhashes_out[found], h, ONEIOS_CDHASH_LEN);
                    }
                    found++;
                }
            }
        }
    }

    free(buf);
    *count_out = found;
    return 0;
}

// ---------------------------------------------------------------------------
// Ad-hoc Mach-O signing (v0x20400, 4 KiB pages, preserving Team ID & ents)
// ---------------------------------------------------------------------------

typedef struct {
    char *ident;
    char *team_id;
    uint8_t *xml_ent_blob;
    size_t xml_ent_len;
    uint8_t *der_ent_blob;
    size_t der_ent_len;
} preserved_sig_meta_t;

static void preserved_sig_meta_free(preserved_sig_meta_t *m) {
    free(m->ident);
    free(m->team_id);
    free(m->xml_ent_blob);
    free(m->der_ent_blob);
    memset(m, 0, sizeof(*m));
}

static char *dup_bounded_cstr(const uint8_t *base, size_t total_len, size_t off) {
    if (off == 0 || off >= total_len) {
        return NULL;
    }
    size_t max_n = total_len - off;
    const uint8_t *nul = (const uint8_t *)memchr(base + off, '\0', max_n);
    size_t slen = nul ? (size_t)(nul - (base + off)) : max_n;
    if (slen == 0) {
        return NULL;
    }
    char *out = (char *)malloc(slen + 1U);
    if (!out) {
        return NULL;
    }
    memcpy(out, base + off, slen);
    out[slen] = '\0';
    return out;
}

static void parse_existing_superblob(const uint8_t *sig, size_t sig_len, preserved_sig_meta_t *out) {
    memset(out, 0, sizeof(*out));
    if (sig_len < 12U || read_be32(sig) != CSMAGIC_EMBEDDED_SIGNATURE) {
        return;
    }
    uint32_t sb_len = read_be32(sig + 4);
    uint32_t count = read_be32(sig + 8);
    if (sb_len < 12U || sb_len > sig_len || count > 64U || 12U + count * 8U > sb_len) {
        return;
    }

    const uint8_t *best_cd = NULL;
    uint32_t best_cd_len = 0;
    int best_is_sha256 = 0;

    for (uint32_t i = 0; i < count; i++) {
        uint32_t boff = read_be32(sig + 12U + i * 8U + 4U);
        if (boff + 8U > sb_len) {
            continue;
        }
        uint32_t magic = read_be32(sig + boff);
        uint32_t blen = read_be32(sig + boff + 4U);
        if (blen < 8U || boff + blen > sb_len) {
            continue;
        }

        if (magic == CSMAGIC_CODEDIRECTORY && blen >= 40U) {
            uint8_t htype = sig[boff + 37U];
            if (!best_cd || (!best_is_sha256 && htype == CS_HASHTYPE_SHA256)) {
                best_cd = sig + boff;
                best_cd_len = blen;
                best_is_sha256 = (htype == CS_HASHTYPE_SHA256);
            }
        } else if (magic == CSMAGIC_EMBEDDED_ENTITLEMENTS && !out->xml_ent_blob) {
            out->xml_ent_blob = (uint8_t *)malloc(blen);
            if (out->xml_ent_blob) {
                memcpy(out->xml_ent_blob, sig + boff, blen);
                out->xml_ent_len = blen;
            }
        } else if (magic == CSMAGIC_EMBEDDED_DER_ENTITLEMENTS && !out->der_ent_blob) {
            out->der_ent_blob = (uint8_t *)malloc(blen);
            if (out->der_ent_blob) {
                memcpy(out->der_ent_blob, sig + boff, blen);
                out->der_ent_len = blen;
            }
        }
    }

    if (best_cd) {
        uint32_t version = read_be32(best_cd + 8U);
        uint32_t ident_off = read_be32(best_cd + 20U);
        out->ident = dup_bounded_cstr(best_cd, best_cd_len, ident_off);
        if (version >= 0x20200U && best_cd_len >= 52U) {
            uint32_t team_off = read_be32(best_cd + 48U);
            out->team_id = dup_bounded_cstr(best_cd, best_cd_len, team_off);
        }
    }
}

static const char *path_basename(const char *path) {
    const char *slash = strrchr(path, '/');
    return (slash && slash[1] != '\0') ? slash + 1 : path;
}

static int sign_thin_arm64_buffer(const uint8_t *in_buf,
                                  size_t in_len,
                                  const char *fallback_ident,
                                  const char *ident_override,
                                  const uint8_t *info_plist_sha256,
                                  const uint8_t *resources_sha256,
                                  uint8_t **out_buf,
                                  size_t *out_len,
                                  uint8_t cdhash_out[ONEIOS_CDHASH_LEN]) {
    if (in_len < 32U || read_le32(in_buf) != MH_MAGIC_64) {
        return -1;
    }
    uint32_t cputype = read_le32(in_buf + 4);
    uint32_t filetype = read_le32(in_buf + 12);
    uint32_t ncmds = read_le32(in_buf + 16);
    uint32_t sizeofcmds = read_le32(in_buf + 20);
    if (cputype != CPU_TYPE_ARM64 || 32ULL + (uint64_t)sizeofcmds > in_len) {
        return -1;
    }

    int has_text = 0, has_linkedit = 0, has_sig = 0;
    uint64_t text_fileoff = 0, text_filesize = 0;
    size_t linkedit_cmd_off = 0;
    uint64_t linkedit_fileoff = 0, linkedit_filesize = 0;
    size_t sig_cmd_off = 0;
    uint32_t existing_sig_off = 0, existing_sig_size = 0;
    uint64_t min_section_off = UINT64_MAX;

    size_t pos = 32U;
    size_t cmds_end = 32U + (size_t)sizeofcmds;
    for (uint32_t i = 0; i < ncmds; i++) {
        if (pos + 8U > cmds_end) {
            return -1;
        }
        uint32_t cmd = read_le32(in_buf + pos);
        uint32_t cmdsize = read_le32(in_buf + pos + 4);
        if (cmdsize < 8U || pos + cmdsize > cmds_end) {
            return -1;
        }

        if ((cmd == LC_ENCRYPTION_INFO_64 && cmdsize >= 24U) || (cmd == LC_ENCRYPTION_INFO && cmdsize >= 20U)) {
            uint32_t cryptid = read_le32(in_buf + pos + 16);
            if (cryptid != 0) {
                // Strictly refuse FairPlay-encrypted binaries.
                return -1;
            }
        } else if (cmd == LC_SEGMENT_64 && cmdsize >= 72U) {
            char segname[17];
            memcpy(segname, in_buf + pos + 8, 16);
            segname[16] = '\0';
            uint64_t fileoff = read_le64(in_buf + pos + 40);
            uint64_t filesize = read_le64(in_buf + pos + 48);
            uint32_t nsects = read_le32(in_buf + pos + 64);

            if (strcmp(segname, "__TEXT") == 0) {
                has_text = 1;
                text_fileoff = fileoff;
                text_filesize = filesize;
            } else if (strcmp(segname, "__LINKEDIT") == 0) {
                has_linkedit = 1;
                linkedit_cmd_off = pos;
                linkedit_fileoff = fileoff;
                linkedit_filesize = filesize;
            }

            if (72ULL + (uint64_t)nsects * 80ULL <= cmdsize) {
                for (uint32_t s = 0; s < nsects; s++) {
                    size_t soff = pos + 72U + (size_t)s * 80U;
                    uint32_t sec_off = read_le32(in_buf + soff + 48);
                    uint64_t sec_sz = read_le64(in_buf + soff + 40);
                    if (sec_off > 0 && sec_sz > 0 && sec_off < min_section_off) {
                        min_section_off = sec_off;
                    }
                }
            }
        } else if (cmd == LC_CODE_SIGNATURE && cmdsize >= 16U) {
            has_sig = 1;
            sig_cmd_off = pos;
            existing_sig_off = read_le32(in_buf + pos + 8);
            existing_sig_size = read_le32(in_buf + pos + 12);
        }

        pos += cmdsize;
    }

    if (!has_text || !has_linkedit) {
        return -1;
    }
    (void)linkedit_filesize;

    preserved_sig_meta_t meta;
    memset(&meta, 0, sizeof(meta));
    if (has_sig && existing_sig_size >= 12U && (uint64_t)existing_sig_off + (uint64_t)existing_sig_size <= in_len) {
        parse_existing_superblob(in_buf + existing_sig_off, existing_sig_size, &meta);
    }

    const char *ident = (ident_override && ident_override[0] != '\0')
                            ? ident_override
                            : (meta.ident && meta.ident[0] != '\0' ? meta.ident : fallback_ident);
    if (!ident || ident[0] == '\0') {
        ident = "a.out";
    }
    const char *team_id = (meta.team_id && meta.team_id[0] != '\0') ? meta.team_id : NULL;

    uint64_t code_limit = 0;
    int need_add_lc_sig = 0;
    if (has_sig) {
        if (existing_sig_off < linkedit_fileoff || existing_sig_off > in_len) {
            preserved_sig_meta_free(&meta);
            return -1;
        }
        code_limit = align_up_u64((uint64_t)existing_sig_off, 16ULL);
    } else {
        if (cmds_end + 16U > min_section_off || cmds_end + 16U > in_len) {
            preserved_sig_meta_free(&meta);
            return -1;
        }
        need_add_lc_sig = 1;
        sig_cmd_off = cmds_end;
        code_limit = align_up_u64((uint64_t)in_len, 16ULL);
    }

    // Build fixed Requirements blob (empty: magic 0xfade0c01, length 12, count 0).
    uint8_t req_blob[12];
    write_be32(req_blob + 0, CSMAGIC_REQUIREMENTS);
    write_be32(req_blob + 4, 12U);
    write_be32(req_blob + 8, 0U);

    // Empty CMS blob wrapper (magic 0xfade0b01, length 8).
    uint8_t cms_blob[8];
    write_be32(cms_blob + 0, CSMAGIC_BLOBWRAPPER);
    write_be32(cms_blob + 4, 8U);

    uint32_t n_special = CSSLOT_REQUIREMENTS;
    if (resources_sha256 != NULL) {
        n_special = CSSLOT_RESOURCEDIR;
    }
    if (meta.xml_ent_blob != NULL) {
        n_special = CSSLOT_ENTITLEMENTS;
    }
    if (meta.der_ent_blob != NULL) {
        n_special = CSSLOT_DER_ENTITLEMENTS;
    }

    size_t ident_size = strlen(ident) + 1U;
    size_t team_size = team_id ? (strlen(team_id) + 1U) : 0U;
    uint32_t ident_off = CS_CD_HEADER_SIZE;
    uint32_t team_off = team_id ? (uint32_t)(ident_off + ident_size) : 0U;
    size_t special_off = CS_CD_HEADER_SIZE + ident_size + team_size;
    size_t hash_offset = special_off + (size_t)n_special * ONEIOS_SHA256_LEN;
    uint64_t n_code_u64 = (code_limit + CS_PAGE_SIZE - 1ULL) / CS_PAGE_SIZE;
    if (n_code_u64 > UINT32_MAX || hash_offset > UINT32_MAX) {
        preserved_sig_meta_free(&meta);
        return -1;
    }
    uint32_t n_code = (uint32_t)n_code_u64;
    uint64_t cd_len_u64 = (uint64_t)hash_offset + (uint64_t)n_code * ONEIOS_SHA256_LEN;
    if (cd_len_u64 > UINT32_MAX) {
        preserved_sig_meta_free(&meta);
        return -1;
    }
    uint32_t cd_len = (uint32_t)cd_len_u64;

    // Count SuperBlob parts: CodeDirectory (0), Requirements (2), optional XML (5),
    // optional DER (7), empty CMS wrapper (0x10000).
    uint32_t n_parts = 3U + (meta.xml_ent_blob ? 1U : 0U) + (meta.der_ent_blob ? 1U : 0U);
    uint64_t sb_header_size = 12ULL + (uint64_t)n_parts * 8ULL;
    uint64_t sb_len_u64 = sb_header_size + cd_len + sizeof(req_blob) + meta.xml_ent_len + meta.der_ent_len + sizeof(cms_blob);
    if (sb_len_u64 > UINT32_MAX) {
        preserved_sig_meta_free(&meta);
        return -1;
    }
    uint32_t sb_len = (uint32_t)sb_len_u64;
    uint64_t alloc_size = align_up_u64((uint64_t)sb_len + 8ULL, 16ULL);
    if (alloc_size > UINT32_MAX || code_limit + alloc_size > MAX_MACHO_FILE_SIZE) {
        preserved_sig_meta_free(&meta);
        return -1;
    }
    size_t new_file_size = (size_t)(code_limit + alloc_size);

    uint8_t *out = (uint8_t *)calloc(1, new_file_size);
    if (!out) {
        preserved_sig_meta_free(&meta);
        return -1;
    }
    size_t copy_len = (in_len < (size_t)code_limit) ? in_len : (size_t)code_limit;
    memcpy(out, in_buf, copy_len);

    // Patch Mach-O header, __LINKEDIT, and LC_CODE_SIGNATURE BEFORE hashing code pages.
    if (need_add_lc_sig) {
        write_le32(out + 16, ncmds + 1U);
        write_le32(out + 20, sizeofcmds + 16U);
        write_le32(out + sig_cmd_off + 0, LC_CODE_SIGNATURE);
        write_le32(out + sig_cmd_off + 4, 16U);
    }
    write_le32(out + sig_cmd_off + 8, (uint32_t)code_limit);
    write_le32(out + sig_cmd_off + 12, (uint32_t)alloc_size);

    uint64_t new_linkedit_filesize = (uint64_t)new_file_size - linkedit_fileoff;
    uint64_t new_linkedit_vmsize = align_up_u64(new_linkedit_filesize, ARM64_VM_PAGE_SIZE);
    write_le64(out + linkedit_cmd_off + 32, new_linkedit_vmsize);
    write_le64(out + linkedit_cmd_off + 48, new_linkedit_filesize);

    // Assemble CodeDirectory blob.
    uint8_t *cd = (uint8_t *)calloc(1, cd_len);
    if (!cd) {
        free(out);
        preserved_sig_meta_free(&meta);
        return -1;
    }
    write_be32(cd + 0, CSMAGIC_CODEDIRECTORY);
    write_be32(cd + 4, cd_len);
    write_be32(cd + 8, CS_SUPPORTSEXECSEG);
    write_be32(cd + 12, CS_ADHOC);
    write_be32(cd + 16, (uint32_t)hash_offset);
    write_be32(cd + 20, ident_off);
    write_be32(cd + 24, n_special);
    write_be32(cd + 28, n_code);
    write_be32(cd + 32, code_limit <= UINT32_MAX ? (uint32_t)code_limit : 0U);
    cd[36] = ONEIOS_SHA256_LEN;
    cd[37] = CS_HASHTYPE_SHA256;
    cd[38] = 0U; // platform
    cd[39] = CS_PAGE_SHIFT;
    write_be32(cd + 40, 0U); // spare2
    write_be32(cd + 44, 0U); // scatterOffset
    write_be32(cd + 48, team_off);
    write_be32(cd + 52, 0U); // spare3
    write_be64(cd + 56, code_limit > UINT32_MAX ? code_limit : 0ULL);
    write_be64(cd + 64, text_fileoff);
    write_be64(cd + 72, text_filesize);
    write_be64(cd + 80, filetype == MH_EXECUTE ? CS_EXECSEG_MAIN_BINARY : 0ULL);

    memcpy(cd + ident_off, ident, ident_size);
    if (team_id) {
        memcpy(cd + team_off, team_id, team_size);
    }

    // Fill special slots: slot -k sits at hash_offset - k * 32.
    if (info_plist_sha256 != NULL && n_special >= CSSLOT_INFOSLOT) {
        memcpy(cd + hash_offset - CSSLOT_INFOSLOT * ONEIOS_SHA256_LEN, info_plist_sha256, ONEIOS_SHA256_LEN);
    }
    if (n_special >= CSSLOT_REQUIREMENTS) {
        uint8_t req_hash[ONEIOS_SHA256_LEN];
        oneios_sha256(req_blob, sizeof(req_blob), req_hash);
        memcpy(cd + hash_offset - CSSLOT_REQUIREMENTS * ONEIOS_SHA256_LEN, req_hash, ONEIOS_SHA256_LEN);
    }
    if (resources_sha256 != NULL && n_special >= CSSLOT_RESOURCEDIR) {
        memcpy(cd + hash_offset - CSSLOT_RESOURCEDIR * ONEIOS_SHA256_LEN, resources_sha256, ONEIOS_SHA256_LEN);
    }
    if (meta.xml_ent_blob != NULL && n_special >= CSSLOT_ENTITLEMENTS) {
        uint8_t ent_hash[ONEIOS_SHA256_LEN];
        oneios_sha256(meta.xml_ent_blob, meta.xml_ent_len, ent_hash);
        memcpy(cd + hash_offset - CSSLOT_ENTITLEMENTS * ONEIOS_SHA256_LEN, ent_hash, ONEIOS_SHA256_LEN);
    }
    if (meta.der_ent_blob != NULL && n_special >= CSSLOT_DER_ENTITLEMENTS) {
        uint8_t der_hash[ONEIOS_SHA256_LEN];
        oneios_sha256(meta.der_ent_blob, meta.der_ent_len, der_hash);
        memcpy(cd + hash_offset - CSSLOT_DER_ENTITLEMENTS * ONEIOS_SHA256_LEN, der_hash, ONEIOS_SHA256_LEN);
    }

    // Hash every 4 KiB page in 0 .. code_limit.
    for (uint32_t p = 0; p < n_code; p++) {
        size_t page_off = (size_t)p * CS_PAGE_SIZE;
        size_t rem = (size_t)code_limit - page_off;
        size_t chunk = rem > CS_PAGE_SIZE ? CS_PAGE_SIZE : rem;
        oneios_sha256(out + page_off, chunk, cd + hash_offset + (size_t)p * ONEIOS_SHA256_LEN);
    }

    // Compute 20-byte SHA-256 CDHash.
    uint8_t cd_digest[ONEIOS_SHA256_LEN];
    oneios_sha256(cd, cd_len, cd_digest);
    memcpy(cdhash_out, cd_digest, ONEIOS_CDHASH_LEN);

    // Assemble SuperBlob at out + code_limit.
    uint8_t *sb = out + code_limit;
    write_be32(sb + 0, CSMAGIC_EMBEDDED_SIGNATURE);
    write_be32(sb + 4, sb_len);
    write_be32(sb + 8, n_parts);

    struct {
        uint32_t slot;
        const uint8_t *data;
        size_t len;
    } parts[5];
    uint32_t pi = 0;
    parts[pi].slot = CSSLOT_CODEDIRECTORY;
    parts[pi].data = cd;
    parts[pi].len = cd_len;
    pi++;
    parts[pi].slot = CSSLOT_REQUIREMENTS;
    parts[pi].data = req_blob;
    parts[pi].len = sizeof(req_blob);
    pi++;
    if (meta.xml_ent_blob) {
        parts[pi].slot = CSSLOT_ENTITLEMENTS;
        parts[pi].data = meta.xml_ent_blob;
        parts[pi].len = meta.xml_ent_len;
        pi++;
    }
    if (meta.der_ent_blob) {
        parts[pi].slot = CSSLOT_DER_ENTITLEMENTS;
        parts[pi].data = meta.der_ent_blob;
        parts[pi].len = meta.der_ent_len;
        pi++;
    }
    parts[pi].slot = CSSLOT_SIGNATURESLOT;
    parts[pi].data = cms_blob;
    parts[pi].len = sizeof(cms_blob);
    pi++;

    uint32_t cursor = (uint32_t)sb_header_size;
    for (uint32_t i = 0; i < pi; i++) {
        write_be32(sb + 12U + i * 8U + 0U, parts[i].slot);
        write_be32(sb + 12U + i * 8U + 4U, cursor);
        memcpy(sb + cursor, parts[i].data, parts[i].len);
        cursor += (uint32_t)parts[i].len;
    }

    free(cd);
    preserved_sig_meta_free(&meta);
    *out_buf = out;
    *out_len = new_file_size;
    return 0;
}

typedef struct {
    uint32_t cputype;
    uint32_t cpusubtype;
    uint32_t align;
    uint32_t reserved;
    uint8_t *data;
    size_t size;
    int owned;
} fat_slice_t;

static int sign_fat_buffer(const uint8_t *in_buf,
                           size_t in_len,
                           const char *fallback_ident,
                           const char *ident_override,
                           const uint8_t *info_plist_sha256,
                           const uint8_t *resources_sha256,
                           uint8_t **out_buf,
                           size_t *out_len,
                           uint8_t (*cdhashes_out)[ONEIOS_CDHASH_LEN],
                           size_t max_hashes,
                           size_t *hash_count_out,
                           uint8_t primary_cdhash_out[ONEIOS_CDHASH_LEN]) {
    uint32_t magic = read_be32(in_buf);
    int is_fat64 = (magic == FAT_MAGIC_64);
    uint32_t nfat = read_be32(in_buf + 4);
    size_t entry_size = is_fat64 ? 32U : 20U;
    if (nfat == 0 || nfat > MAX_FAT_ARCHS || 8ULL + (uint64_t)nfat * entry_size > in_len) {
        return -1;
    }

    fat_slice_t slices[MAX_FAT_ARCHS];
    memset(slices, 0, sizeof(slices));
    size_t signed_count = 0;
    int have_primary = 0;
    int primary_is_arm64e = 0;

    for (uint32_t i = 0; i < nfat; i++) {
        const uint8_t *ent = in_buf + 8U + (size_t)i * entry_size;
        slices[i].cputype = read_be32(ent + 0);
        slices[i].cpusubtype = read_be32(ent + 4);
        uint64_t off = is_fat64 ? read_be64(ent + 8) : (uint64_t)read_be32(ent + 8);
        uint64_t sz = is_fat64 ? read_be64(ent + 16) : (uint64_t)read_be32(ent + 12);
        slices[i].align = is_fat64 ? read_be32(ent + 24) : read_be32(ent + 16);
        slices[i].reserved = is_fat64 ? read_be32(ent + 28) : 0U;
        if (slices[i].align > 16U) {
            slices[i].align = 14U;
        }
        if (off > in_len || sz > in_len - off) {
            goto fail;
        }

        if (slices[i].cputype == CPU_TYPE_ARM64 && sz >= 32ULL && read_le32(in_buf + off) == MH_MAGIC_64) {
            uint8_t h[ONEIOS_CDHASH_LEN];
            if (sign_thin_arm64_buffer(in_buf + off,
                                       (size_t)sz,
                                       fallback_ident,
                                       ident_override,
                                       info_plist_sha256,
                                       resources_sha256,
                                       &slices[i].data,
                                       &slices[i].size,
                                       h) != 0) {
                goto fail;
            }
            slices[i].owned = 1;
            int is_64e = ((slices[i].cpusubtype & CPU_SUBTYPE_MASK) == CPU_SUBTYPE_ARM64E);
            if (!have_primary || (!primary_is_arm64e && is_64e)) {
                memcpy(primary_cdhash_out, h, ONEIOS_CDHASH_LEN);
                if (cdhashes_out && signed_count > 0 && signed_count < max_hashes) {
                    memcpy(cdhashes_out[signed_count], cdhashes_out[0], ONEIOS_CDHASH_LEN);
                    memcpy(cdhashes_out[0], h, ONEIOS_CDHASH_LEN);
                } else if (cdhashes_out && max_hashes > 0) {
                    memcpy(cdhashes_out[0], h, ONEIOS_CDHASH_LEN);
                }
                have_primary = 1;
                primary_is_arm64e = is_64e;
            } else if (cdhashes_out && signed_count < max_hashes) {
                memcpy(cdhashes_out[signed_count], h, ONEIOS_CDHASH_LEN);
            }
            signed_count++;
        } else {
            slices[i].data = (uint8_t *)(in_buf + off);
            slices[i].size = (size_t)sz;
            slices[i].owned = 0;
        }
    }

    if (!have_primary) {
        goto fail;
    }

    uint64_t offsets[MAX_FAT_ARCHS];
    uint64_t cursor = 8ULL + (uint64_t)nfat * entry_size;
    for (uint32_t i = 0; i < nfat; i++) {
        uint64_t a = 1ULL << slices[i].align;
        cursor = align_up_u64(cursor, a);
        offsets[i] = cursor;
        cursor += slices[i].size;
    }
    if ((!is_fat64 && cursor > UINT32_MAX) || cursor > MAX_MACHO_FILE_SIZE) {
        goto fail;
    }

    uint8_t *out = (uint8_t *)calloc(1, (size_t)cursor);
    if (!out) {
        goto fail;
    }
    write_be32(out + 0, magic);
    write_be32(out + 4, nfat);
    for (uint32_t i = 0; i < nfat; i++) {
        uint8_t *ent = out + 8U + (size_t)i * entry_size;
        write_be32(ent + 0, slices[i].cputype);
        write_be32(ent + 4, slices[i].cpusubtype);
        if (is_fat64) {
            write_be64(ent + 8, offsets[i]);
            write_be64(ent + 16, slices[i].size);
            write_be32(ent + 24, slices[i].align);
            write_be32(ent + 28, slices[i].reserved);
        } else {
            write_be32(ent + 8, (uint32_t)offsets[i]);
            write_be32(ent + 12, (uint32_t)slices[i].size);
            write_be32(ent + 16, slices[i].align);
        }
        memcpy(out + offsets[i], slices[i].data, slices[i].size);
    }

    for (uint32_t i = 0; i < nfat; i++) {
        if (slices[i].owned) {
            free(slices[i].data);
        }
    }
    *out_buf = out;
    *out_len = (size_t)cursor;
    if (hash_count_out) {
        *hash_count_out = signed_count;
    }
    return 0;

fail:
    for (uint32_t i = 0; i < nfat; i++) {
        if (slices[i].owned) {
            free(slices[i].data);
        }
    }
    return -1;
}

int oneios_macho_adhoc_sign_ex(const char *path,
                               const char *ident_override,
                               const uint8_t *info_plist_sha256,
                               const uint8_t *resources_sha256,
                               uint8_t (*cdhashes_out)[ONEIOS_CDHASH_LEN],
                               size_t max_hashes,
                               size_t *hash_count_out) {
    if (!path) {
        return -1;
    }
    uint8_t *in_buf = NULL;
    size_t in_len = 0;
    mode_t mode = 0755;
    if (read_entire_file(path, &in_buf, &in_len, &mode) != 0) {
        return -1;
    }
    if (in_len < 32U) {
        free(in_buf);
        return -1;
    }

    const char *fallback_ident = path_basename(path);
    uint8_t *out_buf = NULL;
    size_t out_len = 0;
    uint8_t primary_cdhash[ONEIOS_CDHASH_LEN];
    size_t count = 0;
    int rc = -1;

    uint32_t le = read_le32(in_buf);
    uint32_t be = read_be32(in_buf);
    if (le == MH_MAGIC_64) {
        rc = sign_thin_arm64_buffer(in_buf,
                                    in_len,
                                    fallback_ident,
                                    ident_override,
                                    info_plist_sha256,
                                    resources_sha256,
                                    &out_buf,
                                    &out_len,
                                    primary_cdhash);
        if (rc == 0) {
            if (cdhashes_out && max_hashes > 0) {
                memcpy(cdhashes_out[0], primary_cdhash, ONEIOS_CDHASH_LEN);
            }
            count = 1U;
        }
    } else if (be == FAT_MAGIC || be == FAT_MAGIC_64) {
        rc = sign_fat_buffer(in_buf,
                             in_len,
                             fallback_ident,
                             ident_override,
                             info_plist_sha256,
                             resources_sha256,
                             &out_buf,
                             &out_len,
                             cdhashes_out,
                             max_hashes,
                             &count,
                             primary_cdhash);
    }

    free(in_buf);
    if (rc != 0) {
        return -1;
    }

    // Write signed binary to a fresh vnode and atomically replace path.
    rc = write_atomic_fresh_vnode(path, ".oneios-sign-tmp", out_buf, out_len, mode);
    free(out_buf);
    if (rc != 0) {
        return -1;
    }
    if (hash_count_out) {
        *hash_count_out = count;
    }
    return 0;
}

int oneios_macho_adhoc_sign(const char *path,
                            const char *ident_override,
                            const uint8_t *info_plist_sha256,
                            const uint8_t *resources_sha256,
                            uint8_t cdhash_out[ONEIOS_CDHASH_LEN]) {
    if (!path || !cdhash_out) {
        return -1;
    }
    uint8_t hashes[MAX_FAT_ARCHS][ONEIOS_CDHASH_LEN];
    size_t count = 0;
    if (oneios_macho_adhoc_sign_ex(path,
                                   ident_override,
                                   info_plist_sha256,
                                   resources_sha256,
                                   hashes,
                                   MAX_FAT_ARCHS,
                                   &count) != 0 ||
        count == 0) {
        return -1;
    }
    memcpy(cdhash_out, hashes[0], ONEIOS_CDHASH_LEN);
    return 0;
}

// ---------------------------------------------------------------------------
// TrustCache v2 builder and persistent hash-list file
// ---------------------------------------------------------------------------

static int cmp_cdhash(const void *a, const void *b) {
    return memcmp(a, b, ONEIOS_CDHASH_LEN);
}

static size_t sort_and_dedup_hashes(uint8_t (*hashes)[ONEIOS_CDHASH_LEN], size_t count) {
    if (count <= 1U) {
        return count;
    }
    qsort(hashes, count, ONEIOS_CDHASH_LEN, cmp_cdhash);
    size_t w = 1U;
    for (size_t r = 1U; r < count; r++) {
        if (memcmp(hashes[r], hashes[w - 1U], ONEIOS_CDHASH_LEN) != 0) {
            if (w != r) {
                memcpy(hashes[w], hashes[r], ONEIOS_CDHASH_LEN);
            }
            w++;
        }
    }
    return w;
}

int oneios_trustcache_build_v2(const uint8_t (*hashes)[ONEIOS_CDHASH_LEN],
                               size_t count,
                               uint8_t **out_buf,
                               size_t *out_len) {
    if (!out_buf || !out_len || (count > 0 && !hashes)) {
        return -1;
    }
    if (count > (SIZE_MAX - 24U) / 24U || count > UINT32_MAX) {
        return -1;
    }

    uint8_t (*sorted)[ONEIOS_CDHASH_LEN] = NULL;
    size_t unique = 0;
    if (count > 0) {
        sorted = (uint8_t (*)[ONEIOS_CDHASH_LEN])malloc(count * ONEIOS_CDHASH_LEN);
        if (!sorted) {
            return -1;
        }
        memcpy(sorted, hashes, count * ONEIOS_CDHASH_LEN);
        unique = sort_and_dedup_hashes(sorted, count);
    }

    size_t total = 24U + unique * 24U;
    uint8_t *buf = (uint8_t *)calloc(1, total);
    if (!buf) {
        free(sorted);
        return -1;
    }

    // Version 2 LE
    write_le32(buf + 0, 2U);

    // Deterministic SHA-256-derived UUID over the sorted hash set so each distinct
    // trust cache module gets a unique UUID (XNU rejects duplicate UUIDs).
    oneios_sha256_ctx uctx;
    sha256_init(&uctx);
    static const uint8_t domain[] = "oneios-user-trustcache-v2";
    sha256_update(&uctx, domain, sizeof(domain) - 1U);
    uint8_t cnt_le[4];
    write_le32(cnt_le, (uint32_t)unique);
    sha256_update(&uctx, cnt_le, 4U);
    if (unique > 0) {
        sha256_update(&uctx, (const uint8_t *)sorted, unique * ONEIOS_CDHASH_LEN);
    }
    uint8_t uuid_digest[ONEIOS_SHA256_LEN];
    sha256_final(&uctx, uuid_digest);
    memcpy(buf + 4, uuid_digest, 16U);

    // Entry count LE
    write_le32(buf + 20, (uint32_t)unique);

    // 24-byte TrustCacheEntry2_t records: {hash[20], hash_type=2, flags=0, constraint_category=0, reserved=0}
    for (size_t i = 0; i < unique; i++) {
        uint8_t *ent = buf + 24U + i * 24U;
        memcpy(ent, sorted[i], ONEIOS_CDHASH_LEN);
        ent[20] = CS_HASHTYPE_SHA256;
        ent[21] = 0U;
        ent[22] = 0U;
        ent[23] = 0U;
    }

    free(sorted);
    *out_buf = buf;
    *out_len = total;
    return 0;
}

static void ensure_parent_dir(const char *path) {
    const char *slash = strrchr(path, '/');
    if (!slash || slash == path) {
        return;
    }
    size_t dlen = (size_t)(slash - path);
    char *dir = (char *)malloc(dlen + 1U);
    if (!dir) {
        return;
    }
    memcpy(dir, path, dlen);
    dir[dlen] = '\0';
    for (char *p = dir + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            mkdir(dir, 0755);
            *p = '/';
        }
    }
    mkdir(dir, 0755);
    free(dir);
}

int oneios_trustfile_merge_and_read(const char *trust_file_path,
                                    const uint8_t (*add_hashes)[ONEIOS_CDHASH_LEN],
                                    size_t add_count,
                                    uint8_t (**all_hashes_out)[ONEIOS_CDHASH_LEN],
                                    size_t *all_count_out) {
    if (!trust_file_path || !all_hashes_out || !all_count_out || (add_count > 0 && !add_hashes)) {
        return -1;
    }
    *all_hashes_out = NULL;
    *all_count_out = 0;

    uint8_t *existing_raw = NULL;
    size_t existing_len = 0;
    size_t existing_count = 0;

    int fd = open(trust_file_path, O_RDONLY);
    if (fd >= 0) {
        struct stat st;
        if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 0 ||
            (st.st_size % (off_t)ONEIOS_CDHASH_LEN) != 0) {
            close(fd);
            return -1;
        }
        existing_len = (size_t)st.st_size;
        existing_count = existing_len / ONEIOS_CDHASH_LEN;
        if (existing_len > 0) {
            existing_raw = (uint8_t *)malloc(existing_len);
            if (!existing_raw) {
                close(fd);
                return -1;
            }
            if (pread_full(fd, existing_raw, existing_len, 0) != 0) {
                free(existing_raw);
                close(fd);
                return -1;
            }
        }
        close(fd);
    } else if (errno != ENOENT) {
        return -1;
    }

    if (existing_count > SIZE_MAX / ONEIOS_CDHASH_LEN - add_count) {
        free(existing_raw);
        return -1;
    }
    size_t total_in = existing_count + add_count;
    uint8_t (*merged)[ONEIOS_CDHASH_LEN] = NULL;
    size_t unique = 0;
    if (total_in > 0) {
        merged = (uint8_t (*)[ONEIOS_CDHASH_LEN])malloc(total_in * ONEIOS_CDHASH_LEN);
        if (!merged) {
            free(existing_raw);
            return -1;
        }
        if (existing_count > 0) {
            memcpy(merged, existing_raw, existing_count * ONEIOS_CDHASH_LEN);
        }
        if (add_count > 0) {
            memcpy(merged + existing_count, add_hashes, add_count * ONEIOS_CDHASH_LEN);
        }
        unique = sort_and_dedup_hashes(merged, total_in);
    }
    free(existing_raw);

    if (add_count > 0) {
        ensure_parent_dir(trust_file_path);
        if (write_atomic_fresh_vnode(trust_file_path,
                                     ".tmp",
                                     (const uint8_t *)merged,
                                     unique * ONEIOS_CDHASH_LEN,
                                     0644) != 0) {
            free(merged);
            return -1;
        }
    }

    *all_hashes_out = merged;
    *all_count_out = unique;
    return 0;
}
