// SPDX-License-Identifier: BSD-2-Clause-Patent
// Portable Mach-O inspection, ad-hoc code signing (v0x20400, 4 KiB pages),
// TrustCache v2 serialization, and persistent hash-list management.
// Compiles cleanly on both Linux host (unit tests) and iOS arm64e.

#ifndef ONEIOS_CODESIGN_CORE_H
#define ONEIOS_CODESIGN_CORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ONEIOS_CDHASH_LEN 20U
#define ONEIOS_SHA1_LEN 20U
#define ONEIOS_SHA256_LEN 32U

// Portable SHA-1 / SHA-256 helpers (CommonCrypto on Apple, self-contained on Linux).
void oneios_sha1(const uint8_t *data, size_t len, uint8_t out[ONEIOS_SHA1_LEN]);
void oneios_sha256(const uint8_t *data, size_t len, uint8_t out[ONEIOS_SHA256_LEN]);
int oneios_sha1_file(const char *path, uint8_t out[ONEIOS_SHA1_LEN]);
int oneios_sha256_file(const char *path, uint8_t out[ONEIOS_SHA256_LEN]);

// Read-only Mach-O inspection (thin arm64/64-bit, FAT32, FAT64).
// On success returns 0 and sets *is_macho_out (0 or 1) and *max_cryptid_out
// (maximum cryptid across arm64 slices, or 0 if unencrypted / not Mach-O).
// Returns -1 on I/O error or malformed Mach-O header.
int oneios_macho_inspect(const char *path, int *is_macho_out, uint32_t *max_cryptid_out);

// Read-only extraction of existing SHA-256 CDHashes from a signed thin or FAT Mach-O.
// Writes up to max_hashes 20-byte hashes into cdhashes_out and sets *count_out.
// Returns 0 on success (including if unsigned, with *count_out = 0), -1 on error.
int oneios_macho_get_cdhashes(const char *path,
                              uint8_t (*cdhashes_out)[ONEIOS_CDHASH_LEN],
                              size_t max_hashes,
                              size_t *count_out);

// Ad-hoc sign a thin arm64/arm64e or FAT Mach-O on a fresh vnode (temp + rename).
// Preserves embedded XML (0xfade7171) and DER (0xfade7172) entitlements, existing
// Team ID (teamOffset), and existing identifier unless ident_override is non-empty.
// Optional info_plist_sha256 (slot -1) and resources_sha256 (slot -3) may be NULL.
// Refuses binaries with cryptid != 0.
// Writes the primary arm64/arm64e 20-byte SHA-256 CDHash into cdhash_out.
// Returns 0 on success, -1 on failure.
int oneios_macho_adhoc_sign(const char *path,
                            const char *ident_override,
                            const uint8_t *info_plist_sha256,
                            const uint8_t *resources_sha256,
                            uint8_t cdhash_out[ONEIOS_CDHASH_LEN]);

// Extended variant that also returns every signed arm64/arm64e slice's CDHash
// (e.g. for FAT binaries containing both arm64 and arm64e slices).
int oneios_macho_adhoc_sign_ex(const char *path,
                               const char *ident_override,
                               const uint8_t *info_plist_sha256,
                               const uint8_t *resources_sha256,
                               uint8_t (*cdhashes_out)[ONEIOS_CDHASH_LEN],
                               size_t max_hashes,
                               size_t *hash_count_out);

// Build a version-2 TrustCache module from 20-byte SHA-256 CDHashes.
// Deduplicates and sorts hashes lexicographically.
// Layout: uint32_t version(2) LE, uint8_t uuid[16], uint32_t num_entries LE,
// followed by num_entries x 24-byte TrustCacheEntry2_t {hash[20], 2, 0, 0, 0}.
// Caller frees *out_buf with free(). Returns 0 on success, -1 on error.
int oneios_trustcache_build_v2(const uint8_t (*hashes)[ONEIOS_CDHASH_LEN],
                               size_t count,
                               uint8_t **out_buf,
                               size_t *out_len);

// Read existing raw 20-byte CDHash records from trust_file_path (if present),
// merge add_hashes (when add_count > 0), sort & deduplicate, atomically rewrite
// trust_file_path (when add_count > 0), and return the full sorted list.
// Caller frees *all_hashes_out with free(). Returns 0 on success, -1 on error.
int oneios_trustfile_merge_and_read(const char *trust_file_path,
                                    const uint8_t (*add_hashes)[ONEIOS_CDHASH_LEN],
                                    size_t add_count,
                                    uint8_t (**all_hashes_out)[ONEIOS_CDHASH_LEN],
                                    size_t *all_count_out);

#ifdef __cplusplus
}
#endif

#endif // ONEIOS_CODESIGN_CORE_H
