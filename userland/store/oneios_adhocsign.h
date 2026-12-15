// SPDX-License-Identifier: BSD-2-Clause-Patent
// Native on-device iOS bundle ad-hoc signer and dynamic TrustCache loader.

#ifndef ONEIOS_ADHOCSIGN_H
#define ONEIOS_ADHOCSIGN_H

#include <stddef.h>
#include <stdint.h>

#include "oneios_codesign_core.h"

#ifdef __cplusplus
extern "C" {
#endif

#define ONEIOS_USER_TRUST_FILE "/private/var/oneios/user-trust.bin"
#define ONEIOS_TRUST_LOAD_SYSCTL "kern.oneios_trust_load"

// Reloads all 20-byte CDHashes from trust_file_path (defaults to
// ONEIOS_USER_TRUST_FILE when NULL) and loads the v2 TrustCache into XNU via
// sysctlbyname("kern.oneios_trust_load", ...).
// Succeeds with *loaded_count_out = 0 if the trust file does not exist yet.
// Returns 0 on success, -1 on error (with message in err_buf if provided).
int oneios_trust_reload_file(const char *trust_file_path,
                             size_t *loaded_count_out,
                             char *err_buf,
                             size_t err_cap);

// Merges count CDHashes into trust_file_path (defaults to ONEIOS_USER_TRUST_FILE),
// persists atomically, builds a v2 TrustCache, and loads it via kern.oneios_trust_load.
// Returns 0 on success, -1 on error.
int oneios_trust_register_hashes(const char *trust_file_path,
                                 const uint8_t (*hashes)[ONEIOS_CDHASH_LEN],
                                 size_t count,
                                 size_t *total_count_out,
                                 char *err_buf,
                                 size_t err_cap);

// Returns the current number of persisted CDHashes in trust_file_path (0 if absent).
size_t oneios_trust_file_count(const char *trust_file_path);

// Walks an .app bundle bottom-up (Frameworks/, PlugIns/, then main executable):
// - Refuses if main binary or Frameworks/ binary has cryptid != 0.
// - For PlugIns/*.appex with cryptid != 0: removes the .appex directory if
//   strip_encrypted_plugins != 0, otherwise refuses with a clear error.
// - Updates _CodeSignature/CodeResources on a fresh vnode if present.
// - Ad-hoc signs every Mach-O on a fresh vnode preserving entitlements & Team ID.
// - Persists all CDHashes to ONEIOS_USER_TRUST_FILE and loads kern.oneios_trust_load.
// Returns 0 on success, -1 on error.
int oneios_adhocsign_bundle(const char *app_path,
                            int strip_encrypted_plugins,
                            size_t *signed_count_out,
                            char *err_buf,
                            size_t err_cap);

// Read-only scan of an already-installed .app bundle: if every Mach-O is
// unencrypted (cryptid == 0) and any of its existing SHA-256 CDHashes are not yet
// in ONEIOS_USER_TRUST_FILE, merges and loads them into kern.oneios_trust_load.
// Returns 0 on success, -1 on error.
int oneios_trust_scan_bundle(const char *app_path,
                             size_t *added_count_out,
                             char *err_buf,
                             size_t err_cap);

#ifdef __cplusplus
}
#endif

#endif // ONEIOS_ADHOCSIGN_H
