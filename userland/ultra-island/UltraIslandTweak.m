/* SPDX-License-Identifier: MIT */
#import <Foundation/Foundation.h>
#import <QuartzCore/CALayer.h>
#import <UIKit/UIKit.h>
#import <notify.h>
#import <objc/runtime.h>

#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include "ultra_island_geometry.h"
#include "ultra_island_targets.h"

static NSString *const kOneiOSIslandPrefsPath = @"/private/var/mobile/Library/Preferences/com.oneios.island.plist";
static const struct sockaddr_un kIslandWake = {
    .sun_len = sizeof(struct sockaddr_un), .sun_family = AF_UNIX,
    .sun_path = "/private/var/mobile/Library/Preferences/.oneios-island.sock",
};
static const char *const kOneiOSIslandNotifyName = "org.oneios.island.changed";
static const char *const kOneiOSIslandAppliedName = "org.oneios.island.applied";

typedef void (*RectSetter)(UIView *, SEL, CGRect);
typedef void (*CenterSetter)(UIView *, SEL, CGPoint);
typedef void (*ObjectSetter)(id, SEL, id);
typedef void (*LayoutMethod)(id, SEL);

@interface OneiOSIslandAperture : NSObject
@property(nonatomic, weak) UIView *primary;
@property(nonatomic) OneiOSIslandContent content;
@property(nonatomic) BOOL compactCover;
@end

@implementation OneiOSIslandAperture
@end

@interface OneiOSIslandState : NSObject
@property(nonatomic) CGRect stockFrame;
@property(nonatomic) NSUInteger settingFrame;
@property(nonatomic) BOOL compactFrame;
@property(nonatomic, strong) UIView *offMask;
@property(nonatomic) BOOL curtain;
@property(nonatomic, weak) UIViewController *controller;
@end

@implementation OneiOSIslandState
@end

static RectSetter originalFrame;
static RectSetter originalCurtainFrame;
static RectSetter originalBounds;
static CenterSetter originalCenter;
static ObjectSetter originalElement;
static ObjectSetter originalCurtainUpdate;
static LayoutMethod originalLayout;
static IslandGetter currentElement;
static IslandGetter outgoingElement;
static NSHashTable<UIViewController *> *controllers;
static UIViewController *layoutController;
static OneiOSIslandTargets targets;
static BOOL reportedCompact;
static ultra_island_preferences preferences;
static char stateKey, apertureKey;
static int notifyToken = NOTIFY_TOKEN_INVALID;
static int appliedToken = NOTIFY_TOKEN_INVALID;
static uint64_t pendingStamp;
static dispatch_source_t wakeSource;
static struct timespec lastPlistMtime;
static ino_t lastPlistIno;
static off_t lastPlistSize;
static BOOL hasLastPlistStat;

static OneiOSIslandAperture *apertureFor(UIViewController *controller)
{
    if (!controller)
        return nil;
    OneiOSIslandAperture *aperture = objc_getAssociatedObject(controller, &apertureKey);
    if (!aperture) {
        aperture = [OneiOSIslandAperture new];
        objc_setAssociatedObject(controller, &apertureKey, aperture, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        [controllers addObject:controller];
    }
    return aperture;
}

static OneiOSIslandState *stateFor(UIView *view)
{
    return view ? objc_getAssociatedObject(view, &stateKey) : nil;
}

static OneiOSIslandState *track(UIView *view, UIViewController *controller, BOOL curtain)
{
    OneiOSIslandState *state = stateFor(view);
    if (!state) {
        state = [OneiOSIslandState new];
        state.stockFrame = view.frame;
        state.curtain = curtain;
        objc_setAssociatedObject(view, &stateKey, state, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    }
    if (state.controller != controller)
        state.controller = controller;
    return state;
}

static ultra_island_layout layoutFor(UIView *view, OneiOSIslandState *state)
{
    CGRect stock = state.stockFrame;
    ultra_island_rect local = {stock.origin.x, stock.origin.y, stock.size.width, stock.size.height};
    // Geometry's alpha is a visibility multiplier. SpringBoard owns the actual
    // alpha, including a transition that starts at zero while the pill is idle.
    ultra_island_layout stockLayout = {local, 1.0};
    UIViewController *controller = state.controller;
    if (!controller || preferences.mode == ULTRA_ISLAND_STANDARD)
        return stockLayout;

    OneiOSIslandAperture *aperture = apertureFor(controller);
    OneiOSIslandContent content = aperture.content;
    BOOL hasElement = NO;
    if (content == IslandUnknown) {
        // The first stack update can follow adoption of an already loaded window.
        // Until then leave any existing content, including a privacy light, alone.
        UIView *primary = state.curtain ? islandPrimary(targets, controller) : view;
        hasElement = primary && (currentElement(primary, @selector(elementViewController)) ||
            outgoingElement(primary, @selector(outgoingElementViewController)));
    }
    if (islandNeedsStock(content, hasElement, preferences.hide_active))
        return stockLayout;
    BOOL active = content == IslandActivity;

    UIView *parent = view.superview;
    UIWindowScene *scene = view.window.windowScene ?: controller.viewIfLoaded.window.windowScene;
    id<UICoordinateSpace> space = scene.screen.coordinateSpace;
    if (!space)
        return stockLayout;

    CGRect viewport = space.bounds;
    if (preferences.mode == ULTRA_ISLAND_OFF)
        return ultra_island_compute(viewport.size.width, viewport.size.height,
            local, 1.0, active, preferences);
    if (islandCoverOwnsIdleShape(content, state.curtain, aperture.compactCover))
        return (ultra_island_layout){local, 0.0};
    if (!parent || !view.window || !CGAffineTransformIsIdentity(view.transform))
        return stockLayout;
    CGRect inWindow = CGRectOffset([parent convertRect:stock toCoordinateSpace:space],
        -CGRectGetMinX(viewport), -CGRectGetMinY(viewport));
    ultra_island_rect input = {inWindow.origin.x, inWindow.origin.y, inWindow.size.width, inWindow.size.height};
    ultra_island_layout result = ultra_island_compute(viewport.size.width, viewport.size.height,
        input, 1.0, active, preferences);
    CGRect modified = CGRectMake(result.frame.x, result.frame.y, result.frame.width, result.frame.height);
    if (CGRectEqualToRect(inWindow, modified))
        return (ultra_island_layout){local, result.alpha};
    modified = CGRectOffset(modified, CGRectGetMinX(viewport), CGRectGetMinY(viewport));
    CGRect inParent = [parent convertRect:modified fromCoordinateSpace:space];
    result.frame = (ultra_island_rect){inParent.origin.x, inParent.origin.y,
        inParent.size.width, inParent.size.height};
    return result;
}

static CGRect layoutFrame(ultra_island_layout layout)
{
    return CGRectMake(layout.frame.x, layout.frame.y, layout.frame.width, layout.frame.height);
}

static void reportFrame(UIView *view, OneiOSIslandState *state)
{
    if (reportedCompact || !state.compactFrame || CGRectEqualToRect(view.frame, state.stockFrame))
        return;
    id<UICoordinateSpace> space = view.window.windowScene.screen.coordinateSpace;
    if (!space)
        return;
    CGRect actual = [view.superview convertRect:view.frame toCoordinateSpace:space];
    reportedCompact = YES;
    NSLog(@"oneios-island: compact %@ %.1fx%.1f pt at y=%.1f on %.0fx%.0f pt", NSStringFromClass(view.class),
        actual.size.width, actual.size.height, CGRectGetMinY(actual) - CGRectGetMinY(space.bounds),
        space.bounds.size.width, space.bounds.size.height);
}

static void apply(UIView *view, OneiOSIslandState *state)
{
    if (!state || state.settingFrame)
        return;
    ultra_island_layout layout = layoutFor(view, state);
    CGRect frame = layoutFrame(layout);
    BOOL compact = !CGRectEqualToRect(frame, state.stockFrame);
    BOOL hide = layout.alpha == 0;
    state.settingFrame++;
    if ((compact || state.compactFrame) && !CGRectEqualToRect(view.frame, frame)) {
        (state.curtain ? originalCurtainFrame : originalFrame)(view, @selector(setFrame:), frame);
        [view setNeedsLayout];
    }
    state.compactFrame = compact;
    if (hide || state.offMask)
        state.offMask = islandUpdateOffMask(view, state.offMask, hide);
    reportFrame(view, state);
    state.settingFrame--;
}

static void adjustFrame(UIView *view, SEL cmd, CGRect frame, RectSetter setter, OneiOSIslandState *state)
{
    if (!state || state.settingFrame) {
        setter(view, cmd, frame);
        return;
    }
    state.stockFrame = frame;
    CGRect adjusted = layoutFrame(layoutFor(view, state));
    state.settingFrame++;
    setter(view, cmd, adjusted);
    state.compactFrame = !CGRectEqualToRect(frame, adjusted);
    reportFrame(view, state);
    state.settingFrame--;
}

static void setFrame(UIView *view, SEL cmd, CGRect frame)
{
    adjustFrame(view, cmd, frame, originalFrame, stateFor(view));
}

static void setCurtainFrame(UIView *view, SEL cmd, CGRect frame)
{
    // 24B156 sets the regular and high-level curtain frames during host layout.
    // Neither is a container, and the high-level curtain can live in a second window.
    OneiOSIslandState *state = layoutController ? track(view, layoutController, YES) : stateFor(view);
    adjustFrame(view, cmd, frame, originalCurtainFrame, state);
    if (state && (preferences.mode == ULTRA_ISLAND_OFF || state.offMask))
        apply(view, state);
}

static void setCenter(UIView *view, SEL cmd, CGPoint center)
{
    OneiOSIslandState *state = stateFor(view);
    if (!state || state.settingFrame || !CGAffineTransformIsIdentity(view.transform)) {
        originalCenter(view, cmd, center);
        return;
    }
    // The preferences stack writes contentCenter independently of contentBounds.
    CGRect stock = state.stockFrame;
    stock.origin = CGPointMake(center.x - stock.size.width * 0.5, center.y - stock.size.height * 0.5);
    state.stockFrame = stock;
    CGRect frame = layoutFrame(layoutFor(view, state));
    state.settingFrame++;
    originalCenter(view, cmd, CGPointMake(CGRectGetMidX(frame), CGRectGetMidY(frame)));
    state.settingFrame--;
    if (!CGSizeEqualToSize(frame.size, view.bounds.size))
        apply(view, state);
    else
        state.compactFrame = !CGRectEqualToRect(frame, stock);
}

static void setBounds(UIView *view, SEL cmd, CGRect bounds)
{
    OneiOSIslandState *state = stateFor(view);
    if (!state || state.settingFrame || !CGAffineTransformIsIdentity(view.transform)) {
        originalBounds(view, cmd, bounds);
        return;
    }

    if (CGSizeEqualToSize(view.bounds.size, bounds.size)) {
        originalBounds(view, cmd, bounds);
        return;
    }

    // UIKit holds the view's center fixed when a caller changes its bounds.
    CGRect stock = state.stockFrame;
    stock.origin.x += (stock.size.width - bounds.size.width) * 0.5;
    stock.origin.y += (stock.size.height - bounds.size.height) * 0.5;
    stock.size = bounds.size;
    state.stockFrame = stock;
    ultra_island_layout layout = layoutFor(view, state);
    state.settingFrame++;
    bounds.size = CGSizeMake(layout.frame.width, layout.frame.height);
    originalBounds(view, cmd, bounds);
    CGRect frame = layoutFrame(layout);
    BOOL compact = !CGRectEqualToRect(frame, stock);
    if (compact || state.compactFrame) {
        if (!CGRectEqualToRect(view.frame, frame))
            originalFrame(view, @selector(setFrame:), frame);
    } else {
        state.stockFrame = view.frame;
    }
    state.compactFrame = compact;
    reportFrame(view, state);
    state.settingFrame--;
}

static void setElement(UIView *view, SEL cmd, id element)
{
    OneiOSIslandState *state = stateFor(view);
    BOOL changed = state && currentElement(view, @selector(elementViewController)) != element;
    originalElement(view, cmd, element);
    // The stack settles the primary and any indicator later in the same update.
    // On older builds without that callback, retain the layout-based fallback.
    if (changed && !layoutController)
        [state.controller.viewIfLoaded setNeedsLayout];
}

static NSUInteger syncAperture(UIViewController *controller)
{
    OneiOSIslandAperture *aperture = apertureFor(controller);
    UIView *primary = islandPrimary(targets, controller);
    UIView *old = aperture.primary;
    if (old != primary) {
        OneiOSIslandState *state = stateFor(old);
        if (state && state.controller == controller) {
            // A primary can become a secondary. Give it back exactly as we found it.
            state.controller = nil;
            apply(old, state);
            objc_setAssociatedObject(old, &stateKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        }
        aperture.primary = primary;
    }

    UIView *views[] = {
        originalCurtainFrame ? islandCover(targets, controller, targets.regular) : nil,
        originalCurtainFrame ? islandCover(targets, controller, targets.highLevel) : nil,
        primary,
    };
    NSUInteger count = 0;
    BOOL applied = YES;
    aperture.compactCover = NO;
    for (unsigned i = 0; i < sizeof views / sizeof views[0]; ++i) {
        UIView *view = views[i];
        if (!view)
            continue;
        OneiOSIslandState *state = track(view, controller, view != primary);
        apply(view, state);
        if (!view.window)
            continue;
        if (state.curtain && state.compactFrame && !CGRectEqualToRect(view.frame, state.stockFrame))
            aperture.compactCover = YES;
        ++count;
        if (pendingStamp) {
            if (preferences.mode == ULTRA_ISLAND_OFF ||
                (preferences.mode == ULTRA_ISLAND_PUNCH_DOT &&
                    islandCoverOwnsIdleShape(aperture.content, state.curtain, aperture.compactCover)))
                applied &= state.offMask && view.maskView == state.offMask;
            else if (preferences.mode == ULTRA_ISLAND_PUNCH_DOT)
                applied &= state.compactFrame && !CGRectEqualToRect(view.frame, state.stockFrame);
            else
                applied &= !state.compactFrame && !state.offMask;
        }
    }
    // A successful send only means the datagram was queued. Acknowledge this
    // particular save after it has reached the real, attached views.
    if (pendingStamp && count && applied && appliedToken != NOTIFY_TOKEN_INVALID &&
        notify_set_state(appliedToken, pendingStamp) == NOTIFY_STATUS_OK) {
        notify_post(kOneiOSIslandAppliedName);
        pendingStamp = 0;
    }
    return count;
}

static void updateCurtains(UIViewController *controller, SEL cmd, id sbPreferences)
{
    originalCurtainUpdate(controller, cmd, sbPreferences);
    // SpringBoard also runs this stack from its before-CA observer, with no
    // viewWillLayoutSubviews or setFrame: call when the window size is stable.
    apertureFor(controller).content = islandContent(targets, sbPreferences);
    if (controller != layoutController)
        syncAperture(controller);
}

static void willLayout(id controller, SEL cmd)
{
    UIViewController *previous = layoutController;
    layoutController = controller;
    originalLayout(controller, cmd);
    layoutController = previous;
    syncAperture(controller);
}

static void discoverControllers(void)
{
    for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
        if (![scene isKindOfClass:UIWindowScene.class])
            continue;
        for (UIWindow *window in ((UIWindowScene *)scene).windows)
            apertureFor(islandControllerInWindow(targets, window));
    }
}

static BOOL recordPlistStat(void)
{
    struct stat st;
    if (stat(kOneiOSIslandPrefsPath.fileSystemRepresentation, &st) != 0) {
        BOOL changed = hasLastPlistStat;
        hasLastPlistStat = NO;
        return changed;
    }
    BOOL changed = !hasLastPlistStat ||
        st.st_ino != lastPlistIno ||
        st.st_size != lastPlistSize ||
        st.st_mtimespec.tv_sec != lastPlistMtime.tv_sec ||
        st.st_mtimespec.tv_nsec != lastPlistMtime.tv_nsec;
    lastPlistIno = st.st_ino;
    lastPlistSize = st.st_size;
    lastPlistMtime = st.st_mtimespec;
    hasLastPlistStat = YES;
    return changed;
}

static void reloadPreferences(NSString *source)
{
    if (![NSThread isMainThread]) {
        dispatch_async(dispatch_get_main_queue(), ^{ reloadPreferences(source); });
        return;
    }

    if (!recordPlistStat() && ![source isEqualToString:@"init"])
        return;
    NSURL *url = [NSURL fileURLWithPath:kOneiOSIslandPrefsPath];
    NSError *readErr = nil;
    NSDictionary *plist = [NSDictionary dictionaryWithContentsOfURL:url error:&readErr];
    preferences = (ultra_island_preferences){
        ULTRA_ISLAND_PUNCH_DOT, ULTRA_ISLAND_DEFAULT_OFFSET, ULTRA_ISLAND_DEFAULT_SCALE, false,
    };
    id mode = plist[@"mode"];
    if ([mode isEqual:@"off"])
        preferences.mode = ULTRA_ISLAND_OFF;
    else if ([mode isEqual:@"standard"])
        preferences.mode = ULTRA_ISLAND_STANDARD;
    NSNumber *offset = plist[@"topOffsetPt"];
    NSNumber *scale = plist[@"compactScale"];
    NSNumber *hideActive = plist[@"hideActive"];
    if ([offset isKindOfClass:[NSNumber class]])
        preferences.top_offset_pt = offset.doubleValue;
    if ([scale isKindOfClass:[NSNumber class]])
        preferences.compact_scale = scale.doubleValue;
    if ([hideActive isKindOfClass:[NSNumber class]])
        preferences.hide_active = hideActive.boolValue;
    else if ([plist[@"expandOnLiveActivity"] isKindOfClass:[NSNumber class]])
        preferences.hide_active = ![plist[@"expandOnLiveActivity"] boolValue];

    reportedCompact = NO;
    NSNumber *stamp = plist[@"updatedAtMs"];
    pendingStamp = [stamp isKindOfClass:NSNumber.class] ? stamp.unsignedLongLongValue : 0;
    if (!controllers.count)
        discoverControllers();
    NSUInteger views = 0;
    for (UIViewController *controller in controllers.allObjects)
        views += syncAperture(controller);

    NSLog(@"oneios-island: preferences reloaded (%@) mode=%@ offset=%.2f scale=%.2f hideActive=%d views=%lu plist=%@",
        source ?: @"unknown",
        preferences.mode == ULTRA_ISLAND_STANDARD ? @"standard" :
            (preferences.mode == ULTRA_ISLAND_OFF ? @"off" : @"punch_dot"),
        preferences.top_offset_pt, preferences.compact_scale, preferences.hide_active,
        (unsigned long)views,
        plist ? @"ok" : (readErr ? readErr.localizedDescription : @"defaults"));
}

static void installWakeSocket(void)
{
    // iKernel implements socket readability but does not deliver EVFILT_VNODE.
    // The datagram is only a wakeup. Never accept settings from the sender.
    int fd = socket(AF_UNIX, SOCK_DGRAM, 0);
    if (fd < 0)
        return;
    struct stat st;
    if (lstat(kIslandWake.sun_path, &st) == 0 && S_ISSOCK(st.st_mode) && st.st_uid == geteuid())
        unlink(kIslandWake.sun_path);
    if (fcntl(fd, F_SETFL, O_NONBLOCK) < 0 || fcntl(fd, F_SETFD, FD_CLOEXEC) < 0 ||
        bind(fd, (const struct sockaddr *)&kIslandWake, sizeof(kIslandWake)) < 0) {
        close(fd);
        return;
    }
    chmod(kIslandWake.sun_path, 0600);
    dispatch_source_t src = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, (uintptr_t)fd, 0,
        dispatch_get_main_queue());
    if (!src) {
        unlink(kIslandWake.sun_path);
        close(fd);
        return;
    }
    dispatch_source_set_event_handler(src, ^{
        char byte;
        while (recv(fd, &byte, sizeof(byte), MSG_DONTWAIT) >= 0) {}
        reloadPreferences(@"socket");
    });
    dispatch_source_set_cancel_handler(src, ^{ close(fd); });
    wakeSource = src;
    dispatch_resume(src);
}

/* Replace on the named class even when UIKit supplies the original method. */
static void installMethod(Class cls, SEL selector, Method method, IMP replacement)
{
    class_replaceMethod(cls, selector, replacement, method_getTypeEncoding(method));
}

static void installHooks(void)
{
    targets = islandTargets();
    Class container = targets.container;
    Class curtain = targets.curtain;
    Class controller = targets.controller;
    SEL updateSelector = sel_registerName("_handleCurtainUpdatesFromPreferences:");
    SEL layoutSelector = @selector(viewWillLayoutSubviews);
    SEL frameSelector = @selector(setFrame:);
    SEL boundsSelector = @selector(setBounds:);
    SEL centerSelector = @selector(setCenter:);
    SEL elementSelector = @selector(setElementViewController:);
    Method update = checkedMethod(controller, updateSelector, @encode(void), @encode(id));
    Method layout = checkedMethod(controller, layoutSelector, @encode(void), NULL);
    Method frame = checkedMethod(container, frameSelector, @encode(void), @encode(CGRect));
    Method curtainFrame = checkedMethod(curtain, frameSelector, @encode(void), @encode(CGRect));
    Method bounds = checkedMethod(container, boundsSelector, @encode(void), @encode(CGRect));
    Method center = checkedMethod(container, centerSelector, @encode(void), @encode(CGPoint));
    Method element = checkedMethod(container, elementSelector, @encode(void), @encode(id));
    Method current = checkedMethod(container, @selector(elementViewController), @encode(id), NULL);
    Method outgoing = checkedMethod(container, @selector(outgoingElementViewController), @encode(id), NULL);
    if (!targets.primary || !layout || !frame || !bounds || !element || !current || !outgoing) {
        NSLog(@"oneios-island: SpringBoard aperture ABI unavailable (container=%d controller=%d "
              @"primary=%d layout=%d frame=%d bounds=%d element=%d current=%d outgoing=%d)",
            container != Nil, controller != Nil, targets.primary != NULL, layout != NULL, frame != NULL,
            bounds != NULL, element != NULL, current != NULL, outgoing != NULL);
        return;
    }

    currentElement = (IslandGetter)method_getImplementation(current);
    outgoingElement = (IslandGetter)method_getImplementation(outgoing);
    originalLayout = (LayoutMethod)method_getImplementation(layout);
    originalFrame = (RectSetter)method_getImplementation(frame);
    originalBounds = (RectSetter)method_getImplementation(bounds);
    originalElement = (ObjectSetter)method_getImplementation(element);
    controllers = [NSHashTable weakObjectsHashTable];
    if (curtainFrame && [curtain isSubclassOfClass:UIView.class]) {
        originalCurtainFrame = (RectSetter)method_getImplementation(curtainFrame);
        installMethod(curtain, frameSelector, curtainFrame, (IMP)setCurtainFrame);
    }
    if (update) {
        originalCurtainUpdate = (ObjectSetter)method_getImplementation(update);
        installMethod(controller, updateSelector, update, (IMP)updateCurtains);
    }
    if (center) {
        originalCenter = (CenterSetter)method_getImplementation(center);
        installMethod(container, centerSelector, center, (IMP)setCenter);
    }
    installMethod(controller, layoutSelector, layout, (IMP)willLayout);
    installMethod(container, frameSelector, frame, (IMP)setFrame);
    installMethod(container, boundsSelector, bounds, (IMP)setBounds);
    if (!originalCurtainUpdate)
        installMethod(container, elementSelector, element, (IMP)setElement);

    uint32_t status = notify_register_dispatch(kOneiOSIslandNotifyName, &notifyToken,
        dispatch_get_main_queue(), ^(int unused) {
            (void)unused;
            reloadPreferences(@"notify");
        });
    notify_register_check(kOneiOSIslandAppliedName, &appliedToken);
    [NSNotificationCenter.defaultCenter addObserverForName:UIWindowDidBecomeVisibleNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) {
            UIViewController *owner = islandControllerInWindow(targets, note.object);
            if (owner)
                syncAperture(owner);
        }];
    installWakeSocket();
    reloadPreferences(@"init");
    NSLog(@"oneios-island: SpringBoard aperture installed (curtain=%d notify=%u socket=%d stack=%d covers=%d)",
        originalCurtainFrame != NULL, status, wakeSource != nil, update != NULL,
        targets.regular != NULL && targets.highLevel != NULL);
}

__attribute__((constructor))
static void initialize(void)
{
    @autoreleasepool {
        NSString *bundleId = [NSBundle mainBundle].bundleIdentifier;
        if (!bundleId || [bundleId caseInsensitiveCompare:@"com.apple.springboard"] != NSOrderedSame)
            return;
        const char *model = getenv("ONEIOS_ULTRA_MODEL");
        if (!ultra_island_supported_model(model)) {
            NSLog(@"oneios-island: skipped in %@ (unsupported ONEIOS_ULTRA_MODEL=%s)",
                bundleId, model ? model : "(unset)");
            return;
        }
        NSLog(@"oneios-island: loaded in %@ (model=%s)", bundleId, model);
        dispatch_async(dispatch_get_main_queue(), ^{ installHooks(); });
    }
}
