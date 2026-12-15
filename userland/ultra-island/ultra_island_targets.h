/* SPDX-License-Identifier: MIT */
#ifndef ONEIOS_ULTRA_ISLAND_TARGETS_H
#define ONEIOS_ULTRA_ISLAND_TARGETS_H

#import <objc/runtime.h>
#include <string.h>

typedef id (*IslandGetter)(id, SEL);

/* GNU libobjc includes the argument frame size/offset after the type. */
static BOOL islandTypeMatches(const char *type, const char *expected)
{
    size_t len = strlen(expected);
    return !strncmp(type, expected, len) && type[len + strspn(type + len, "0123456789")] == '\0';
}

static Method checkedMethod(Class cls, SEL selector, const char *result, const char *argument)
{
    Method method = cls ? class_getInstanceMethod(cls, selector) : NULL;
    if (!method || method_getNumberOfArguments(method) != (argument ? 3 : 2))
        return NULL;
    char type[129] = {0};
    method_getReturnType(method, type, sizeof type - 1);
    if (!islandTypeMatches(type, result))
        return NULL;
    if (argument) {
        method_getArgumentType(method, 2, type, sizeof type - 1);
        if (!islandTypeMatches(type, argument))
            return NULL;
    }
    return method;
}

/* On 24B156 the regular and super-high-level sensor covers belong to the same
 * controller. They need not share a window or have a primary container. */
typedef struct {
    Class window;
    Class controller;
    Class curtain;
    Class container;
    Ivar regular;
    Ivar highLevel;
    IslandGetter primary;
    Class preferences;
    IslandGetter indicator;
    IslandGetter elements;
} OneiOSIslandTargets;

static Ivar islandObjectIvar(Class cls, const char *name)
{
    Ivar ivar = cls ? class_getInstanceVariable(cls, name) : NULL;
    const char *type = ivar ? ivar_getTypeEncoding(ivar) : NULL;
    return type && type[0] == '@' ? ivar : NULL;
}

static IslandGetter islandGetter(Class cls, const char *name)
{
    Method method = checkedMethod(cls, sel_registerName(name), @encode(id), NULL);
    return method ? (IslandGetter)method_getImplementation(method) : NULL;
}

static OneiOSIslandTargets islandTargets(void)
{
    Class controller = objc_getClass("SBSystemApertureViewController");
    Class preferences = objc_getClass("SBSAPreferences");
    return (OneiOSIslandTargets){
        objc_getClass("SBSystemApertureWindow"),
        controller,
        objc_getClass("_SBSystemApertureMagiciansCurtainView"),
        objc_getClass("SBSystemApertureContainerView"),
        islandObjectIvar(controller, "_magiciansCurtainView"),
        islandObjectIvar(controller, "_highLevelMagiciansCurtainView"),
        islandGetter(controller, "_primaryContainerView"),
        preferences,
        islandGetter(preferences, "indicatorContainerViewDescription"),
        islandGetter(preferences, "elementDescriptions"),
    };
}

/* 24B156 puts a capture-visibility shim at the root of each Jindo window.
 * Its loaded child owns the real views. Do not load unrelated controllers or
 * walk the entire SpringBoard view tree on layout or on each slider tick. */
static UIViewController *islandControllerInWindow(OneiOSIslandTargets targets, UIWindow *window)
{
    if (!targets.window || !targets.controller || ![window isKindOfClass:targets.window])
        return nil;
    UIViewController *root = window.rootViewController;
    if ([root isKindOfClass:targets.controller])
        return root;
    NSArray *children = root.childViewControllers;
    for (NSUInteger i = 0; i < children.count; ++i) {
        UIViewController *child = [children objectAtIndex:i];
        if ([child isKindOfClass:targets.controller])
            return child;
    }
    return nil;
}

static UIView *islandCover(OneiOSIslandTargets targets, UIViewController *controller, Ivar ivar)
{
    if (!ivar || !targets.curtain || ![controller isKindOfClass:targets.controller])
        return nil;
    id cover = object_getIvar(controller, ivar);
    return [cover isKindOfClass:targets.curtain] ? cover : nil;
}

static UIView *islandPrimary(OneiOSIslandTargets targets, UIViewController *controller)
{
    if (!targets.primary || !targets.container || ![controller isKindOfClass:targets.controller])
        return nil;
    id view = targets.primary(controller, sel_registerName("_primaryContainerView"));
    return [view isKindOfClass:targets.container] ? view : nil;
}

typedef enum {
    IslandUnknown, IslandIdle, IslandActivity, IslandIndicator,
} OneiOSIslandContent;

/* Mirror SBSAContextAndPreferencesRepresentAnyContentVisible. An outgoing
 * controller is weakly held and can survive its dismissal. A distinct privacy
 * indicator must never inherit the user's hide-active preference. */
static OneiOSIslandContent islandContent(OneiOSIslandTargets targets, id preferences)
{
    if (!targets.indicator || !targets.elements || ![preferences isKindOfClass:targets.preferences])
        return IslandUnknown;
    if (targets.indicator(preferences, sel_registerName("indicatorContainerViewDescription")))
        return IslandIndicator;
    NSArray *descriptions = targets.elements(preferences, sel_registerName("elementDescriptions"));
    if (descriptions && ![descriptions isKindOfClass:objc_getClass("NSArray")])
        return IslandUnknown;
    return descriptions.count ? IslandActivity : IslandIdle;
}

static BOOL islandNeedsStock(OneiOSIslandContent content, BOOL hasElement, BOOL hideActive)
{
    return content == IslandIndicator || (content == IslandActivity && !hideActive) ||
        (content == IslandUnknown && hasElement);
}

// The sensor covers already draw the compact silhouette. Keep the empty
// content container at the bounds and center that SpringBoard validates.
static BOOL islandCoverOwnsIdleShape(OneiOSIslandContent content, BOOL curtain, BOOL compactCover)
{
    return !curtain && compactCover && content == IslandIdle;
}

/* 24B156 reads the model alpha back after a transition. Clamping it to zero in
 * Off made the same transition start again at each preference validation. A
 * transparent mask on just this view leaves SpringBoard's value untouched.
 * Never replace a UIKit or Core Animation mask belonging to the system. */
static UIView *islandUpdateOffMask(UIView *view, UIView *owned, BOOL hide)
{
    if (owned && view.maskView == owned) {
        if (hide)
            return owned;
        view.maskView = nil;
    } else if (hide && !view.maskView && !view.layer.mask) {
        UIView *clear = [UIView new];
        clear.frame = CGRectMake(0, 0, 1, 1);
        clear.opaque = NO;
        clear.userInteractionEnabled = NO;
        clear.alpha = 0;
        view.maskView = clear;
        return clear;
    }
    return nil;
}

#endif
