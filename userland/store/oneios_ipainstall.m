// SPDX-License-Identifier: BSD-2-Clause-Patent
// LSApplicationWorkspace wrapper for installing, uninstalling, and listing iOS user apps.

#import <Foundation/Foundation.h>
#import <objc/runtime.h>

#include "oneios_ipainstall.h"

#include <dlfcn.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

@protocol OneiOSLSApplicationProxy <NSObject>
@optional
- (NSString *)applicationIdentifier;
- (NSString *)bundleIdentifier;
- (NSString *)applicationType;
- (NSString *)localizedName;
- (NSString *)itemName;
- (NSString *)shortVersionString;
- (NSString *)bundleVersion;
- (NSURL *)bundleURL;
@end

@protocol OneiOSLSApplicationWorkspace <NSObject>
@optional
+ (id<OneiOSLSApplicationWorkspace>)defaultWorkspace;
- (BOOL)installApplication:(NSURL *)path withOptions:(NSDictionary *)options error:(NSError **)error;
- (BOOL)uninstallApplication:(NSString *)identifier withOptions:(NSDictionary *)options error:(NSError **)error;
- (BOOL)uninstallApplication:(NSString *)identifier withOptions:(NSDictionary *)options;
- (NSArray<id<OneiOSLSApplicationProxy>> *)allInstalledApplications;
- (NSArray<id<OneiOSLSApplicationProxy>> *)allApplications;
@end

@protocol OneiOSMIInstallOptions <NSObject>
@optional
- (instancetype)initWithLegacyOptionsDictionary:(NSDictionary *)dict;
- (void)setInstallTargetType:(unsigned long long)type;
- (void)setUserInitiated:(BOOL)v;
- (void)setAllowLocalProvisioned:(BOOL)v;
- (void)setSkipWatchAppInstall:(BOOL)v;
- (void)setSkipBlacklist:(BOOL)v;
@end

@protocol OneiOSIXAppInstallCoordinator <NSObject>
@optional
+ (void)installApplication:(NSURL *)url
             consumeSource:(BOOL)consumeSource
                   options:(id)options
                completion:(void (^)(id result, NSError *error))completion;
+ (BOOL)uninstallAppWithBundleID:(NSString *)bundleID error:(NSError **)error;
@end

static NSString *format_error_chain(NSError *error) {
    if (!error) {
        return @"unknown error";
    }
    NSMutableString *s = [NSMutableString string];
    NSError *cur = error;
    int depth = 0;
    while (cur && depth < 5) {
        if (depth > 0) {
            [s appendString:@" <- "];
        }
        [s appendFormat:@"%@ (domain=%@ code=%ld)",
                        cur.localizedDescription ?: @"?",
                        cur.domain ?: @"none",
                        (long)cur.code];
        cur = cur.userInfo[NSUnderlyingErrorKey];
        depth++;
    }
    return s;
}

static void __attribute__((format(printf, 3, 4))) set_err(char *err_buf, size_t err_cap, const char *fmt, ...) {
    if (!err_buf || err_cap == 0) {
        return;
    }
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(err_buf, err_cap, fmt, ap);
    va_end(ap);
}

static id<OneiOSLSApplicationWorkspace> get_workspace(char *err_buf, size_t err_cap) {
    Class cls = NSClassFromString(@"LSApplicationWorkspace");
    if (!cls) {
        dlopen("/System/Library/Frameworks/CoreServices.framework/CoreServices", RTLD_LAZY | RTLD_GLOBAL);
        cls = NSClassFromString(@"LSApplicationWorkspace");
    }
    if (!cls) {
        dlopen("/System/Library/Frameworks/MobileCoreServices.framework/MobileCoreServices", RTLD_LAZY | RTLD_GLOBAL);
        cls = NSClassFromString(@"LSApplicationWorkspace");
    }
    if (!cls) {
        set_err(err_buf, err_cap, "LSApplicationWorkspace class unavailable");
        return nil;
    }
    id<OneiOSLSApplicationWorkspace> ws = [(id)cls defaultWorkspace];
    if (!ws) {
        set_err(err_buf, err_cap, "[LSApplicationWorkspace defaultWorkspace] returned nil");
        return nil;
    }
    return ws;
}

int oneios_ipainstall_app(const char *app_bundle_path,
                          const char *itunes_metadata_plist_path,
                          char *err_buf,
                          size_t err_cap) {
    if (!app_bundle_path || app_bundle_path[0] == '\0') {
        set_err(err_buf, err_cap, "empty app bundle path");
        return -1;
    }

    @autoreleasepool {
        NSString *appPath = [NSString stringWithUTF8String:app_bundle_path];
        NSURL *appURL = [NSURL fileURLWithPath:appPath isDirectory:YES];
        NSMutableDictionary *legacyOptions = [NSMutableDictionary dictionaryWithObject:@"User" forKey:@"PackageType"];

        if (itunes_metadata_plist_path && itunes_metadata_plist_path[0] != '\0') {
            NSString *metaPath = [NSString stringWithUTF8String:itunes_metadata_plist_path];
            NSData *metaData = [NSData dataWithContentsOfFile:metaPath];
            if (metaData && metaData.length > 0) {
                legacyOptions[@"iTunesMetadata"] = metaData;
            }
        }

        // iOS 17+/27 removed MobileInstallationInstallForLaunchServices, making
        // -[LSApplicationWorkspace installApplication:withOptions:error:] return OSStatus -4
        // (unimpErr). Prefer InstallCoordination's +[IXAppInstallCoordinator installApplication:...].
        dlopen("/System/Library/PrivateFrameworks/MobileInstallation.framework/MobileInstallation",
               RTLD_LAZY | RTLD_GLOBAL);
        dlopen("/System/Library/PrivateFrameworks/InstallCoordination.framework/InstallCoordination",
               RTLD_LAZY | RTLD_GLOBAL);

        Class ixCls = NSClassFromString(@"IXAppInstallCoordinator");
        if (ixCls && [ixCls respondsToSelector:@selector(installApplication:consumeSource:options:completion:)]) {
            id<OneiOSMIInstallOptions> miOpts = nil;
            Class miOptsCls = NSClassFromString(@"MIInstallOptions");
            if (miOptsCls) {
                id raw = [miOptsCls alloc];
                if ([raw respondsToSelector:@selector(initWithLegacyOptionsDictionary:)]) {
                    miOpts = [raw initWithLegacyOptionsDictionary:legacyOptions];
                } else {
                    miOpts = [raw init];
                }
                if (miOpts) {
                    if ([miOpts respondsToSelector:@selector(setUserInitiated:)]) {
                        [miOpts setUserInitiated:YES];
                    }
                    if ([miOpts respondsToSelector:@selector(setAllowLocalProvisioned:)]) {
                        [miOpts setAllowLocalProvisioned:YES];
                    }
                    if ([miOpts respondsToSelector:@selector(setSkipWatchAppInstall:)]) {
                        [miOpts setSkipWatchAppInstall:YES];
                    }
                    if ([miOpts respondsToSelector:@selector(setSkipBlacklist:)]) {
                        [miOpts setSkipBlacklist:YES];
                    }
                }
            }

            // iOS 27.2.1's _IXSimpleInstallerDelegate calls this completion with TWO arguments:
            // (result, nil) from coordinatorDidCompleteSuccessfully:forApplicationRecord: and
            // (nil, reason) from coordinator:canceledWithReason:client: (installd's refusal, e.g.
            // MIInstallerErrorDomain 86/77, is that reason). A one-argument block read `result` as the
            // error: every refused install answered "ok" and every successful one crashed oneios-ipa.
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block NSError *installError = nil;
            __block BOOL completed = NO;
            [(id)ixCls installApplication:appURL
                            consumeSource:NO
                                  options:miOpts
                               completion:^(id result, NSError *error) {
                                   installError = [error isKindOfClass:[NSError class]] ? error : nil;
                                   (void)result;
                                   completed = YES;
                                   dispatch_semaphore_signal(sem);
                               }];
            dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, (int64_t)180 * NSEC_PER_SEC);
            if (dispatch_semaphore_wait(sem, deadline) != 0 || !completed) {
                set_err(err_buf, err_cap, "IXAppInstallCoordinator installApplication timed out after 180s");
                return -1;
            }
            if (installError) {
                set_err(err_buf,
                        err_cap,
                        "IXAppInstallCoordinator failed: %s",
                        format_error_chain(installError).UTF8String);
                return -1;
            }
            // Success: the cancel path always hands over its reason, so no error means installed.
            return 0;
        }

        id<OneiOSLSApplicationWorkspace> ws = get_workspace(err_buf, err_cap);
        if (!ws) {
            return -1;
        }
        if (![ws respondsToSelector:@selector(installApplication:withOptions:error:)]) {
            set_err(err_buf, err_cap, "LSApplicationWorkspace missing installApplication:withOptions:error:");
            return -1;
        }

        NSError *error = nil;
        BOOL ok = [ws installApplication:appURL withOptions:legacyOptions error:&error];
        if (!ok) {
            set_err(err_buf, err_cap, "installApplication failed: %s", format_error_chain(error).UTF8String);
            return -1;
        }
        return 0;
    }
}

int oneios_ipauninstall_app(const char *bundle_id, char *err_buf, size_t err_cap) {
    if (!bundle_id || bundle_id[0] == '\0') {
        set_err(err_buf, err_cap, "empty bundle identifier");
        return -1;
    }

    @autoreleasepool {
        id<OneiOSLSApplicationWorkspace> ws = get_workspace(err_buf, err_cap);
        if (!ws) {
            return -1;
        }
        NSString *bid = [NSString stringWithUTF8String:bundle_id];
        if ([ws respondsToSelector:@selector(uninstallApplication:withOptions:error:)]) {
            NSError *error = nil;
            BOOL ok = [ws uninstallApplication:bid withOptions:nil error:&error];
            if (!ok) {
                set_err(err_buf,
                        err_cap,
                        "uninstallApplication(%s) failed: %s",
                        bundle_id,
                        error ? error.localizedDescription.UTF8String : "unknown error");
                return -1;
            }
            return 0;
        }
        if ([ws respondsToSelector:@selector(uninstallApplication:withOptions:)]) {
            BOOL ok = [ws uninstallApplication:bid withOptions:nil];
            if (!ok) {
                set_err(err_buf, err_cap, "uninstallApplication(%s) returned NO", bundle_id);
                return -1;
            }
            return 0;
        }
        set_err(err_buf, err_cap, "LSApplicationWorkspace missing uninstallApplication selector");
        return -1;
    }
}

static NSString *safe_string(NSString *s) {
    return ([s isKindOfClass:[NSString class]]) ? s : @"";
}

char *oneios_ipalist_user_apps_json(char *err_buf, size_t err_cap) {
    @autoreleasepool {
        id<OneiOSLSApplicationWorkspace> ws = get_workspace(err_buf, err_cap);
        if (!ws) {
            return NULL;
        }

        NSArray<id<OneiOSLSApplicationProxy>> *apps = nil;
        if ([ws respondsToSelector:@selector(allInstalledApplications)]) {
            apps = [ws allInstalledApplications];
        } else if ([ws respondsToSelector:@selector(allApplications)]) {
            apps = [ws allApplications];
        } else {
            set_err(err_buf, err_cap, "LSApplicationWorkspace missing allInstalledApplications selector");
            return NULL;
        }

        NSMutableArray<NSDictionary *> *out = [NSMutableArray array];
        for (id<OneiOSLSApplicationProxy> app in apps) {
            NSString *type = [app respondsToSelector:@selector(applicationType)] ? [app applicationType] : nil;
            if (![type isKindOfClass:[NSString class]] || ![type isEqualToString:@"User"]) {
                continue;
            }

            NSString *bundleId = nil;
            if ([app respondsToSelector:@selector(applicationIdentifier)]) {
                bundleId = [app applicationIdentifier];
            }
            if ((!bundleId || bundleId.length == 0) && [app respondsToSelector:@selector(bundleIdentifier)]) {
                bundleId = [app bundleIdentifier];
            }

            NSString *name = nil;
            if ([app respondsToSelector:@selector(localizedName)]) {
                name = [app localizedName];
            }
            if ((!name || name.length == 0) && [app respondsToSelector:@selector(itemName)]) {
                name = [app itemName];
            }

            NSString *version = nil;
            if ([app respondsToSelector:@selector(shortVersionString)]) {
                version = [app shortVersionString];
            }
            if ((!version || version.length == 0) && [app respondsToSelector:@selector(bundleVersion)]) {
                version = [app bundleVersion];
            }

            NSURL *url = [app respondsToSelector:@selector(bundleURL)] ? [app bundleURL] : nil;
            NSString *path = ([url isKindOfClass:[NSURL class]] && url.path) ? url.path : @"";

            [out addObject:@{
                @"bundleId": safe_string(bundleId),
                @"name": safe_string(name),
                @"version": safe_string(version),
                @"path": safe_string(path),
            }];
        }

        [out sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
            return [a[@"bundleId"] compare:b[@"bundleId"]];
        }];

        NSError *jsonErr = nil;
        NSData *jsonData = [NSJSONSerialization dataWithJSONObject:out
                                                           options:NSJSONWritingPrettyPrinted
                                                             error:&jsonErr];
        if (!jsonData) {
            set_err(err_buf,
                    err_cap,
                    "JSON serialization failed: %s",
                    jsonErr ? jsonErr.localizedDescription.UTF8String : "unknown");
            return NULL;
        }
        char *res = (char *)malloc(jsonData.length + 1U);
        if (!res) {
            set_err(err_buf, err_cap, "out of memory");
            return NULL;
        }
        memcpy(res, jsonData.bytes, jsonData.length);
        res[jsonData.length] = '\0';
        return res;
    }
}
