// ABI shim for APIs with Objective-C completion blocks. Never prompt for TCC
// and never fall back to an unfiltered screen or untargeted keyboard events.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dlfcn.h>

// ScreenCaptureKit, CGWindowList and the SkyLight calls below assert that this
// process already has a WindowServer connection (CGS_REQUIRE_INIT). A CLI has
// none until something asks for one; CGMainDisplayID opens it without showing
// a Dock icon, activating the process or prompting for any permission.
static void ensureWindowServer(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{ (void)CGMainDisplayID(); });
}
static void *skylight(const char *name) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{ dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight", RTLD_LAZY | RTLD_GLOBAL); });
    return dlsym(RTLD_DEFAULT, name);
}
typedef int SLConnection;
static SLConnection mainConnection(void) {
    SLConnection (*connection)(void) = skylight("SLSMainConnectionID");
    return connection ? connection() : 0;
}
// Spaces a window is on (all space kinds). Empty for a window that was never
// ordered in: it shows on no desktop and cannot be captured or acted on.
static NSArray *windowSpaces(CGWindowID wid) {
    CFArrayRef (*copy)(SLConnection, int, CFArrayRef) = skylight("SLSCopySpacesForWindows");
    SLConnection cid = mainConnection();
    if (!copy || !cid) return nil;
    return CFBridgingRelease(copy(cid, 7, (__bridge CFArrayRef)@[@(wid)]));
}
static uint64_t activeSpace(void) {
    uint64_t (*active)(SLConnection) = skylight("SLSGetActiveSpace");
    SLConnection cid = mainConnection();
    return active && cid ? active(cid) : 0;
}
static NSDictionary *failure(NSString *reason) { return @{ @"error":reason }; }
// JSON true/false on every architecture (@(BOOL) boxes a char on x86_64).
static NSNumber *flag(BOOL value) { return value ? @YES : @NO; }
static NSString *const refused = @"Computer use is not available in this session.";
static NSString *const stale = @"Nothing was sent. Take a fresh app_screenshot and try again.";
static NSDictionary *bounds(CGRect b) {
    return @{@"x":@(b.origin.x), @"y":@(b.origin.y), @"w":@(b.size.width), @"h":@(b.size.height)};
}
static BOOL waitFor(dispatch_semaphore_t sem) {
    return dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) == 0;
}
static NSRunningApplication *running(NSString *bundle) {
    NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:bundle];
    return apps.count == 1 ? apps.firstObject : nil;
}
// Installed apps come from the application folders only (2.1.346 lists no
// CoreServices agent unless it is running). A bundle's name is its localized
// CFBundleDisplayName, then CFBundleName, then the file name.
static NSString *bundleName(NSBundle *b, NSURL *url) {
    for (NSString *key in @[@"CFBundleDisplayName", @"CFBundleName"]) {
        id name = [b objectForInfoDictionaryKey:key];
        if ([name isKindOfClass:NSString.class] && [name length]) return name;
    }
    return url.lastPathComponent.stringByDeletingPathExtension;
}
static NSArray *inventory(void) {
    NSMutableDictionary *index = [NSMutableDictionary dictionary];
    NSFileManager *fm = NSFileManager.defaultManager;
    for (NSString *dir in @[@"/Applications", @"/System/Applications", [NSHomeDirectory() stringByAppendingPathComponent:@"Applications"]]) {
        // Not NSDirectoryEnumerationSkipsHiddenFiles: the Safari link carries
        // the hidden flag. Dot files are still skipped.
        NSDirectoryEnumerator *files = [fm enumeratorAtURL:[NSURL fileURLWithPath:dir] includingPropertiesForKeys:nil options:NSDirectoryEnumerationSkipsPackageDescendants errorHandler:nil];
        for (NSURL *url in files) {
            if (files.level > 2 || [url.lastPathComponent hasPrefix:@"."]) { [files skipDescendants]; continue; }
            if (![url.pathExtension.lowercaseString isEqual:@"app"]) continue;
            // Safari and Feedback Assistant are links into a cryptex; the app
            // keeps its link path, which is also how it was installed.
            NSBundle *b = [NSBundle bundleWithURL:url.URLByResolvingSymlinksInPath];
            NSString *bid = b.bundleIdentifier;
            if (!bid || index[bid] || [b.infoDictionary[@"LSBackgroundOnly"] boolValue] || [b.infoDictionary[@"LSUIElement"] boolValue]) continue;
            index[bid] = @{@"bundleId":bid, @"displayName":bundleName(b, url), @"path":url.path, @"isRunning":@NO};
        }
    }
    // Finder lives in CoreServices but is always offered.
    NSURL *finder = [NSURL fileURLWithPath:@"/System/Library/CoreServices/Finder.app"];
    NSBundle *finderBundle = [NSBundle bundleWithURL:finder];
    if (finderBundle.bundleIdentifier && !index[finderBundle.bundleIdentifier])
        index[finderBundle.bundleIdentifier] = @{@"bundleId":finderBundle.bundleIdentifier, @"displayName":bundleName(finderBundle, finder), @"path":finder.path, @"isRunning":@NO};
    for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
        if (app.activationPolicy != NSApplicationActivationPolicyRegular || !app.bundleIdentifier || !app.localizedName) continue;
        NSDictionary *installed = index[app.bundleIdentifier];
        NSString *path = app.bundleURL.path ?: @"";
        NSMutableDictionary *entry = [@{@"bundleId":app.bundleIdentifier, @"displayName":installed[@"displayName"] ?: app.localizedName,
            @"path":installed[@"path"] ?: path, @"isRunning":@YES, @"pid":@(app.processIdentifier)} mutableCopy];
        if (installed && ![installed[@"path"] isEqual:path]) entry[@"isRunningFromDevPath"] = @YES;
        index[app.bundleIdentifier] = entry;
    }
    return index.allValues;
}
static NSArray *windows(CGWindowListOption option, CGWindowID wid) {
    return CFBridgingRelease(CGWindowListCopyWindowInfo(option, wid));
}
static CGRect rect(NSDictionary *w) {
    CGRect b = CGRectZero;
    CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(__bridge NSString *)kCGWindowBounds], &b);
    return b;
}
static id attribute(AXUIElementRef element, CFStringRef name);
static BOOL safeWindow(AXUIElementRef win);
static BOOL safeElement(AXUIElementRef element);

// AX exposes a window's geometry but not its WindowServer number as an
// attribute. A bounds-only match could silently target another stacked window.
static CGWindowID windowNumber(AXUIElementRef win) {
    static AXError (*get)(AXUIElementRef, CGWindowID *);
    static dispatch_once_t once;
    dispatch_once(&once, ^{ get = dlsym(RTLD_DEFAULT, "_AXUIElementGetWindow"); });
    CGWindowID number = 0;
    return win && get && get(win, &number) == kAXErrorSuccess ? number : 0;
}
static NSArray *axWindows(NSRunningApplication *app) {
    if (!app || app.terminated) return @[];
    AXUIElementRef ax = AXUIElementCreateApplication(app.processIdentifier);
    if (!ax) return @[];
    AXUIElementSetMessagingTimeout(ax, 0.25);
    NSArray *array = attribute(ax, kAXWindowsAttribute);
    CFRelease(ax);
    return array ?: @[];
}
// One AX round trip per element: role, subrole, title, description, position,
// size and children, each NSNull when the element does not answer it.
static NSArray *nodeAttributes(void) {
    static NSArray *names;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ names = @[(__bridge NSString *)kAXRoleAttribute, (__bridge NSString *)kAXSubroleAttribute,
        (__bridge NSString *)kAXTitleAttribute, (__bridge NSString *)kAXDescriptionAttribute, (__bridge NSString *)kAXPositionAttribute,
        (__bridge NSString *)kAXSizeAttribute, (__bridge NSString *)kAXChildrenAttribute]; });
    return names;
}
enum { NodeRole, NodeSubrole, NodeTitle, NodeDescription, NodePosition, NodeSize, NodeChildren };
static NSArray *readNode(AXUIElementRef node) {
    CFArrayRef values = NULL;
    if (AXUIElementCopyMultipleAttributeValues(node, (__bridge CFArrayRef)nodeAttributes(), 0, &values) != kAXErrorSuccess || !values) return nil;
    NSMutableArray *out = [CFBridgingRelease(values) mutableCopy];
    if (out.count != nodeAttributes().count) return nil;
    for (NSUInteger i = 0; i < out.count; i++) {
        CFTypeRef v = (__bridge CFTypeRef)out[i];
        if (CFGetTypeID(v) == AXValueGetTypeID() && AXValueGetType((AXValueRef)v) == kAXValueTypeAXError) out[i] = NSNull.null;
    }
    return out;
}
static NSString *text(id value) { return [value isKindOfClass:NSString.class] && [value length] ? value : nil; }
static BOOL nodeFrame(NSArray *node, CGRect *frame) {
    id pos = node[NodePosition], size = node[NodeSize];
    if (pos == NSNull.null || size == NSNull.null || CFGetTypeID((__bridge CFTypeRef)pos) != AXValueGetTypeID() || CFGetTypeID((__bridge CFTypeRef)size) != AXValueGetTypeID()) return NO;
    return AXValueGetValue((__bridge AXValueRef)pos,kAXValueCGPointType,&frame->origin) && AXValueGetValue((__bridge AXValueRef)size,kAXValueCGSizeType,&frame->size);
}
// 2.1.346 keeps the first 80 characters of a title: app_ax_find never
// matches past them (probed with 68- to 83-character titles).
static NSString *titlePrefix(NSString *title) {
    if (title.length <= 80) return title;
    __block NSUInteger characters = 0, end = 0;
    [title enumerateSubstringsInRange:NSMakeRange(0, title.length) options:NSStringEnumerationByComposedCharacterSequences | NSStringEnumerationSubstringNotRequired
        usingBlock:^(NSString *substring, NSRange range, NSRange enclosing, BOOL *stop) {
            if (++characters > 80) { *stop = YES; return; }
            end = NSMaxRange(range);
        }];
    return [title substringToIndex:end];
}
// What an element-list entry pins: role, subrole, title (AXTitle, else
// AXDescription, as 2.1.346 lists them) and the element's own frame. An
// indexed action re-reads this from the element under the point.
static NSMutableDictionary *identity(NSArray *node, NSString *role, CGRect frame) {
    NSMutableDictionary *out = [@{@"role":role,@"frame":bounds(frame)} mutableCopy];
    NSString *subrole = text(node[NodeSubrole]);
    NSString *title = titlePrefix(text(node[NodeTitle]) ?: text(node[NodeDescription]));
    if (subrole) out[@"subrole"] = subrole;
    if (title) out[@"title"] = title;
    return out;
}
static NSDictionary *elementIdentity(AXUIElementRef element) {
    NSArray *node = readNode(element);
    NSString *role = text(node[NodeRole]);
    CGRect frame;
    return role && nodeFrame(node,&frame) ? identity(node,role,frame) : nil;
}
// The roles 2.1.346's (compiled Swift) window walk lists, probed against it on
// CUBenchTarget builds holding every AppKit control and made-up roles. Any
// other role (window, group, scroll area, table, split group, radio group,
// list, progress/level indicator, ...) is walked through but not listed.
static NSSet *listedRoles(void) {
    static NSSet *roles;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ roles = [NSSet setWithArray:@[@"AXButton",@"AXCell",@"AXCheckBox",@"AXComboBox",@"AXDisclosureTriangle",
        @"AXHeading",@"AXImage",@"AXIncrementor",@"AXLink",@"AXMenu",@"AXMenuButton",@"AXMenuItem",@"AXOutline",@"AXPopUpButton",
        @"AXRadioButton",@"AXRow",@"AXScrollBar",@"AXSearchField",@"AXSlider",@"AXStaticText",@"AXTab",@"AXTabGroup",@"AXTextArea",
        @"AXTextField",@"AXToolbar",@"AXValueIndicator",@"AXWebArea"]]; });
    return roles;
}
typedef struct {
    pid_t pid;
    NSMutableArray *menus, *items;
    NSUInteger visited;
    NSTimeInterval until;
    BOOL truncated;
} Walk;
// 2.1.346 lists at most 200 elements and then says the walk was truncated.
static const NSUInteger listedCap = 200, visitCap = 4000, depthCap = 64;
static BOOL walkFull(Walk *walk) {
    if (walk->menus.count + walk->items.count >= listedCap || walk->visited >= visitCap || NSProcessInfo.processInfo.systemUptime >= walk->until) walk->truncated = YES;
    return walk->truncated;
}
// Depth-first, in AX child order. Tables and outlines contribute their
// visible rows only (no columns or header); a scroll area clips what it holds;
// an open menu and everything in it is listed ahead of the rest.
static void visit(AXUIElementRef node, CGRect clip, BOOL inMenu, NSUInteger depth, Walk *walk) {
    if (walkFull(walk)) return;
    walk->visited++;
    pid_t pid = 0;
    if (AXUIElementGetPid(node,&pid) || pid != walk->pid) return;
    NSArray *attrs = readNode(node);
    if (!attrs) return;
    NSString *role = text(attrs[NodeRole]);
    CGRect frame = CGRectNull, visible = CGRectNull;
    if (role && nodeFrame(attrs,&frame)) visible = CGRectIntersection(frame,clip);
    inMenu = inMenu || [role isEqual:@"AXMenu"];
    if (role && [listedRoles() containsObject:role] && !CGRectIsEmpty(visible)) {
        NSMutableDictionary *item = identity(attrs,role,frame);
        item[@"bounds"] = bounds(visible);
        [inMenu ? walk->menus : walk->items addObject:item];
    }
    if (depth >= depthCap) return;
    id children = attrs[NodeChildren];
    if ([role isEqual:@"AXTable"] || [role isEqual:@"AXOutline"]) children = attribute(node,kAXVisibleRowsAttribute) ?: children;
    if (![children isKindOfClass:NSArray.class]) return;
    CGRect inner = [role isEqual:@"AXScrollArea"] ? visible : clip;
    for (id child in children) {
        if (walkFull(walk)) return;
        visit((__bridge AXUIElementRef)child, inner, inMenu, depth + 1, walk);
    }
}
// The captured window's element list. When a sheet is open only the sheet is
// walked. Coordinates stay those of the window.
static NSDictionary *summary(NSRunningApplication *app, CGWindowID wid, CGRect area) {
    Walk walk = {app.processIdentifier, [NSMutableArray array], [NSMutableArray array], 0, NSProcessInfo.processInfo.systemUptime + 0.4, NO};
    for (id win in axWindows(app)) {
        if (windowNumber((__bridge AXUIElementRef)win) != wid) continue;
        NSArray *children = attribute((__bridge AXUIElementRef)win,kAXChildrenAttribute);
        for (id child in children) {
            if ([attribute((__bridge AXUIElementRef)child,kAXRoleAttribute) isEqual:@"AXSheet"]) { children = @[child]; break; }
        }
        for (id child in children) visit((__bridge AXUIElementRef)child, area, NO, 1, &walk);
        break;
    }
    [walk.menus addObjectsFromArray:walk.items];
    return @{@"items":walk.menus, @"truncated":flag(walk.truncated)};
}
static NSArray *listWindows(NSRunningApplication *app) {
    NSMutableArray *out = [NSMutableArray array];
    if (!app) return out;
    NSMutableDictionary *byID = [NSMutableDictionary dictionary];
    for (id win in axWindows(app)) {
        CGWindowID wid = windowNumber((__bridge AXUIElementRef)win);
        if (wid) byID[@(wid)] = win;
    }
    for (NSDictionary *w in windows(kCGWindowListOptionAll, 0)) {
        if ([w[@"kCGWindowOwnerPID"] intValue] != app.processIdentifier || [w[@"kCGWindowLayer"] intValue] != 0 || CGRectIsEmpty(rect(w))) continue;
        AXUIElementRef win = (__bridge AXUIElementRef)byID[w[@"kCGWindowNumber"]];
        BOOL main = [attribute(win,kAXMainAttribute) boolValue];
        BOOL minimized = [attribute(win,kAXMinimizedAttribute) boolValue];
        BOOL onscreen = [w[@"kCGWindowIsOnscreen"] boolValue];
        // A window that is on no Space was never shown (AppKit keeps such
        // windows around); it is not a window of the app the user can see.
        if (!onscreen && !minimized && !app.hidden && [windowSpaces([w[@"kCGWindowNumber"] unsignedIntValue]) count] == 0) continue;
        NSDictionary *info = @{@"windowId":w[@"kCGWindowNumber"], @"rawTitle":w[@"kCGWindowName"] ?: @"",
            @"isMain":flag(main), @"isMinimized":flag(minimized), @"isHidden":flag(app.hidden), @"isAuxiliary":flag(win == NULL),
            @"isOffSpace":flag(!app.hidden && !minimized && !onscreen), @"bounds":bounds(rect(w))};
        [out insertObject:info atIndex:main ? 0 : out.count];
    }
    return out;
}
static NSDictionary *openApp(NSString *bid, BOOL activate) {
    NSRunningApplication *app = running(bid);
    BOOL already = app != nil;
    if (!app || activate) {
        NSWorkspace *ws = NSWorkspace.sharedWorkspace;
        NSURL *url = [ws URLForApplicationWithBundleIdentifier:bid];
        if (!url || ![[NSBundle bundleWithURL:url].bundleIdentifier isEqual:bid]) return failure([@"No application found for bundle ID " stringByAppendingString:bid]);
        NSWorkspaceOpenConfiguration *config = NSWorkspaceOpenConfiguration.configuration;
        config.activates = activate;
        config.promptsUserIfNeeded = NO;
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block NSRunningApplication *opened;
        [ws openApplicationAtURL:url configuration:config completionHandler:^(NSRunningApplication *result, NSError *error) {
            opened = error ? nil : result;
            dispatch_semaphore_signal(done);
        }];
        if (!waitFor(done) || ![opened.bundleIdentifier isEqual:bid]) return failure(refused);
        app = opened;
    }
    return @{@"pid":@(app.processIdentifier), @"firstWindowId":listWindows(app).firstObject[@"windowId"] ?: NSNull.null, @"wasAlreadyOpen":flag(already), @"cameToFront":flag(app.active), @"reopened":@NO};
}

static BOOL fits(size_t w, size_t h) {
    return w <= 1568 && h <= 1568 && ((w+27)/28)*((h+27)/28) <= 1568;
}
static CGSize imageSize(CGSize points, CGFloat scale) {
    size_t w = MAX(1, lround(points.width*scale)), h = MAX(1, lround(points.height*scale));
    if (fits(w,h)) return CGSizeMake(w,h);
    BOOL portrait = h > w;
    size_t lo = 1, hi = MAX(w,h);
    double ratio = (double)MIN(w,h) / hi;
    while (hi > lo+1) {
        size_t mid = (lo+hi)/2;
        if (fits(mid, MAX(1,lround(mid*ratio)))) lo = mid; else hi = mid;
    }
    size_t other = MAX(1,lround(lo*ratio));
    return portrait ? CGSizeMake(other,lo) : CGSizeMake(lo,other);
}

static NSNumber *resolveDisplay(NSArray *allowed, id preferredArg, BOOL autoResolve);
static NSArray *displays(void);
API_AVAILABLE(macos(14.0))
static NSDictionary *capture(NSArray *args, BOOL single) {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block SCShareableContent *content;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:!single completionHandler:^(SCShareableContent *result, NSError *error) {
        content = error ? nil : result;
        dispatch_semaphore_signal(ready);
    }];
    if (!waitFor(ready) || !content) return failure(@"Screenshot capture returned nil (permission missing or SCContentFilter failure)");
    SCContentFilter *filter;
    CGRect area;
    NSMutableDictionary *out = [NSMutableDictionary dictionary];
    if (single) {
        NSRunningApplication *app = running(args[0]);
        if (!app) return failure([@"App not running: " stringByAppendingString:args[0]]);
        NSNumber *wid = args[1] == NSNull.null ? listWindows(app).firstObject[@"windowId"] : args[1];
        SCWindow *window = nil;
        for (SCWindow *w in content.windows) {
            if (w.windowID == wid.unsignedIntValue && w.owningApplication.processID == app.processIdentifier && [w.owningApplication.bundleIdentifier isEqual:args[0]]) { window = w; break; }
        }
        if (!window) return failure(@"window_not_offered");
        area = window.frame;
        filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:window];
        out[@"resolvedWindowId"] = wid;
        out[@"pid"] = @(app.processIdentifier);
        out[@"windowBounds"] = bounds(area);
    } else {
        SCDisplay *display = nil;
        // 2.1.346 `resolvePrepareCapture`: the display is resolved and
        // captured in one call; the answer names every attached display.
        BOOL autoResolve = [args count] > 5 && [args[5] boolValue];
        CGDirectDisplayID wanted = [resolveDisplay(args[0], [args count] > 4 ? args[4] : NSNull.null, autoResolve) unsignedIntValue];
        for (SCDisplay *d in content.displays) if (d.displayID == wanted) { display = d; break; }
        if (!display) return failure(@"CU display unavailable");
        area = display.frame;
        // 2.1.346 `captureScreenWithExclusion` (swift @315,061,216): the
        // desktop and the system's menu-bar agents stay; every other app that
        // is not granted is left out, this terminal included.
        NSSet *system = [NSSet setWithArray:@[@"com.apple.wallpaper.agent", @"com.apple.controlcenter", @"com.apple.SystemUIServer",
            @"com.apple.TextInputSwitcher", @"com.apple.wifi.WiFiAgent", @"com.apple.AccessibilityUIServer", @"com.apple.loginwindow"]];
        NSMutableArray *excluded = [NSMutableArray array];
        for (SCRunningApplication *a in content.applications) {
            NSString *bid = a.bundleIdentifier;
            BOOL granted = bid.length && [args[0] containsObject:bid] && a.processID == running(bid).processIdentifier && a.processID != getpid();
            if (!granted && ![system containsObject:bid]) [excluded addObject:a];
        }
        filter = [[SCContentFilter alloc] initWithDisplay:display excludingApplications:excluded exceptingWindows:@[]];
        out[@"displayId"] = @(display.displayID);
        out[@"displays"] = displays();
        out[@"displayWidth"] = @(area.size.width);
        out[@"displayHeight"] = @(area.size.height);
        out[@"originX"] = @(area.origin.x);
        out[@"originY"] = @(area.origin.y);
    }
    if (CGRectIsEmpty(area)) return failure(@"CU display unavailable");
    SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
    BOOL zoom = args[3] != NSNull.null;
    CGSize size = area.size;
    if (zoom) {
        NSDictionary *region = args[3];
        if (![region[@"bounds"] isEqual:bounds(area)]) return failure(@"Zoom region is outside the window's current bounds");
        CGRect source = CGRectMake([region[@"x"] doubleValue],[region[@"y"] doubleValue],[region[@"w"] doubleValue],[region[@"h"] doubleValue]);
        if (CGRectIsEmpty(source) || !CGRectContainsRect((CGRect){CGPointZero,size},source)) return failure(@"Zoom region is outside the window's current bounds");
        size = source.size;
        config.sourceRect = source;
    }
    CGSize target = imageSize(size, single && !zoom ? 1 : filter.pointPixelScale);
    double scale = [args[2] doubleValue];
    config.width = MAX(1,lround(target.width*scale));
    config.height = MAX(1,lround(target.height*scale));
    config.showsCursor = NO;
    config.ignoreShadowsSingleWindow = YES;
    config.ignoreShadowsDisplay = YES;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block NSBitmapImageRep *bitmap;
    [SCScreenshotManager captureImageWithFilter:filter configuration:config completionHandler:^(CGImageRef image, NSError *error) {
        if (!error && image) bitmap = [[NSBitmapImageRep alloc] initWithCGImage:image];
        dispatch_semaphore_signal(done);
    }];
    if (!waitFor(done) || !bitmap) return failure(@"SCScreenshotManager returned no image");
    NSData *jpeg = [bitmap representationUsingType:NSBitmapImageFileTypeJPEG properties:@{NSImageCompressionFactor:single ? @0.75 : args[1]}];
    if (!jpeg) return failure(@"JPEG encode failed");
    out[@"base64"] = [jpeg base64EncodedStringWithOptions:0];
    out[@"width"] = @(target.width);
    out[@"height"] = @(target.height);
    if (single && !zoom) {
        NSDictionary *walk = summary(running(args[0]),[out[@"resolvedWindowId"] unsignedIntValue],area);
        out[@"axSummary"] = walk[@"items"];
        if ([walk[@"truncated"] boolValue]) out[@"summaryTruncated"] = @YES;
    }
    out[@"bounds"] = bounds(area);
    return out;
}

static id attribute(AXUIElementRef element, CFStringRef name) {
    CFTypeRef value = NULL;
    if (!element || AXUIElementCopyAttributeValue(element, name, &value) != kAXErrorSuccess) return nil;
    return CFBridgingRelease(value);
}
// The session is on the console and its screen is unlocked: input may be sent.
static BOOL screenOpen(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    return session && [session[@"kCGSSessionOnConsoleKey"] boolValue] && ![session[@"CGSSessionScreenIsLocked"] boolValue];
}
// Keyboard input also waits while a password field holds secure input; mouse
// input does not (2.1.346 checks `secureInputPid` for type and key only).
static BOOL unlocked(void) {
    return screenOpen() && !IsSecureEventInputEnabled();
}
// 337 `Le` (@352,065,063) for an app_* action on a locked screen, and 337
// `gc(undefined)` (@352,092,035) for a keyboard action under secure input.
static NSString *const lockedText = @"The screen is locked. app_screenshot continues to work in background mode, but actions (click, type, key, scroll, drag) need the screen unlocked \u2014 macOS blocks window-level Accessibility while locked. Screenshot to observe; act once the user returns.";
static NSString *const secureText = @"A password field has secure input active; keyboard actions are blocked. Ask the user to dismiss it, or try again shortly.";
static CGPoint point(NSArray *pair) { return CGPointMake([pair[0] doubleValue], [pair[1] doubleValue]); }
static NSDictionary *under(CGPoint p) {
    for (NSDictionary *w in windows(kCGWindowListOptionOnScreenOnly, 0)) {
        if ([w[@"kCGWindowAlpha"] doubleValue] > 0 && CGRectContainsPoint(rect(w), p)) return w;
    }
    return nil;
}
static BOOL clearInput(void) {
    CGEventFlags mask = kCGEventFlagMaskShift | kCGEventFlagMaskControl | kCGEventFlagMaskAlternate | kCGEventFlagMaskCommand;
    if (CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState) & mask) return NO;
    for (int button = 0; button < 3; ++button) if (CGEventSourceButtonState(kCGEventSourceStateHIDSystemState, button)) return NO;
    return CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventKeyDown) > 0.25;
}
static BOOL sameWindow(AXUIElementRef window, NSDictionary *b) {
    id pos = attribute(window, kAXPositionAttribute), size = attribute(window, kAXSizeAttribute);
    CGPoint p; CGSize s;
    return pos && size && AXValueGetValue((__bridge AXValueRef)pos, kAXValueCGPointType, &p) && AXValueGetValue((__bridge AXValueRef)size, kAXValueCGSizeType, &s) && [bounds((CGRect){p,s}) isEqual:b];
}
static BOOL safeElement(AXUIElementRef element) {
    NSString *role = attribute(element, kAXRoleAttribute);
    NSString *subrole = attribute(element, kAXSubroleAttribute);
    return role && ![subrole isEqual:@"AXSecureTextField"] && ![role isEqual:@"AXSheet"] && ![role isEqual:@"AXMenuBar"] && ![role isEqual:@"AXMenuItem"];
}
static BOOL safeWindow(AXUIElementRef win) {
    if (![attribute(win,kAXSubroleAttribute) isEqual:@"AXStandardWindow"] || [attribute(win,kAXModalAttribute) boolValue]) return NO;
    NSArray *children = attribute(win,kAXChildrenAttribute);
    if (!children) return NO;
    for (id child in children) {
        if ([attribute((__bridge AXUIElementRef)child,kAXRoleAttribute) isEqual:@"AXSheet"]) return NO;
    }
    return YES;
}
static BOOL keyEvent(pid_t pid, CGKeyCode code, CGEventFlags flags, bool down) {
    CGEventRef e = CGEventCreateKeyboardEvent(NULL, code, down);
    if (!e) return NO;
    CGEventSetFlags(e, flags);
    CGEventPostToPid(pid, e);
    CFRelease(e);
    return YES;
}
static CGPoint cursor(void) {
    CGEventRef e = CGEventCreate(NULL);
    CGPoint p = e ? CGEventGetLocation(e) : CGPointZero;
    if (e) CFRelease(e);
    return p;
}
static BOOL mouseEvent(pid_t pid, CGEventType type, CGPoint p, CGEventFlags flags) {
    CGEventRef e = CGEventCreateMouseEvent(NULL, type, p, kCGMouseButtonLeft);
    if (!e) return NO;
    CGEventSetIntegerValueField(e, kCGMouseEventClickState, 1);
    CGEventSetFlags(e, flags);
    CGEventPostToPid(pid, e);
    CFRelease(e);
    return YES;
}
static BOOL keyPair(pid_t pid, CGKeyCode code, CGEventFlags flags, NSString *text) {
    CGEventRef down = CGEventCreateKeyboardEvent(NULL, code, true), up = CGEventCreateKeyboardEvent(NULL, code, false);
    if (!down || !up) { if (down) CFRelease(down); if (up) CFRelease(up); return NO; }
    CGEventSetFlags(down, flags); CGEventSetFlags(up, flags);
    if (text) {
        UniChar chars[20]; [text getCharacters:chars range:NSMakeRange(0,text.length)];
        CGEventKeyboardSetUnicodeString(down,text.length,chars);
        CGEventKeyboardSetUnicodeString(up,text.length,chars);
    }
    CGEventPostToPid(pid,down); CGEventPostToPid(pid,up);
    CFRelease(down); CFRelease(up);
    return YES;
}
// The roles from the window down to the element's parent, as 2.1.346 names the
// path a background action took (337 `descentPath` @352,157,543).
static NSArray *descent(AXUIElementRef element) {
    NSMutableArray *roles = [NSMutableArray array];
    id node = attribute(element, kAXParentAttribute);
    for (int depth = 0; node && depth < 32; depth++) {
        NSString *role = text(attribute((__bridge AXUIElementRef)node, kAXRoleAttribute)) ?: @"";
        [roles insertObject:role atIndex:0];
        if ([role isEqual:@"AXWindow"]) break;
        node = attribute((__bridge AXUIElementRef)node, kAXParentAttribute);
    }
    return roles;
}
// A background action that took effect: what it did (`axOp`) to which element.
static NSDictionary *acted(AXUIElementRef element, NSString *op, BOOL writable) {
    NSMutableDictionary *out = [elementIdentity(element) mutableCopy] ?: [NSMutableDictionary dictionary];
    [out removeObjectForKey:@"frame"];
    if (!out[@"role"]) out[@"role"] = @"AXUnknown";
    out[@"outcome"] = @"ok";
    out[@"axOp"] = op;
    out[@"descentPath"] = descent(element);
    if (writable) out[@"textWritable"] = @YES;
    return @{@"dispatch":out};
}
// A click on an editable text element places the caret under the point
// (2.1.346 `set AXSelectedTextRange={loc:N,len:0}`); below the last line of
// text it goes to the end. Nil when the element takes no caret.
static NSString *placeCaret(AXUIElementRef element, CGPoint p) {
    NSString *role = attribute(element, kAXRoleAttribute);
    Boolean settable = false;
    if ((![role isEqual:@"AXTextField"] && ![role isEqual:@"AXTextArea"]) ||
        AXUIElementIsAttributeSettable(element, kAXSelectedTextRangeAttribute, &settable) != kAXErrorSuccess || !settable) return nil;
    NSNumber *count = attribute(element, kAXNumberOfCharactersAttribute);
    if (![count isKindOfClass:NSNumber.class]) return nil;
    CFIndex characters = count.longValue, location = 0;
    NSString *note = @"";
    if (characters > 0) {
        CFRange last = CFRangeMake(characters - 1, 1);
        AXValueRef lastRange = AXValueCreate(kAXValueCFRangeType, &last), at = AXValueCreate(kAXValueCGPointType, &p);
        CFTypeRef box = NULL, found = NULL;
        CGRect lastBox = CGRectNull;
        CFRange hit;
        if (lastRange && AXUIElementCopyParameterizedAttributeValue(element, kAXBoundsForRangeParameterizedAttribute, lastRange, &box) == kAXErrorSuccess && box) {
            AXValueGetValue((AXValueRef)box, kAXValueCGRectType, &lastBox);
        }
        if (!CGRectIsNull(lastBox) && p.y > CGRectGetMaxY(lastBox)) {
            location = characters;
            note = @" (below last line; moved to end of text)";
        } else if (at && AXUIElementCopyParameterizedAttributeValue(element, kAXRangeForPositionParameterizedAttribute, at, &found) == kAXErrorSuccess && found
                   && AXValueGetValue((AXValueRef)found, kAXValueCFRangeType, &hit) && hit.location >= 0 && hit.location <= characters) {
            location = hit.location;
        } else {
            location = -1;
        }
        if (lastRange) CFRelease(lastRange);
        if (at) CFRelease(at);
        if (box) CFRelease(box);
        if (found) CFRelease(found);
        if (location < 0) return nil;
    }
    CFRange caret = CFRangeMake(location, 0), now;
    AXValueRef value = AXValueCreate(kAXValueCFRangeType, &caret);
    AXError set = value ? AXUIElementSetAttributeValue(element, kAXSelectedTextRangeAttribute, value) : kAXErrorFailure;
    if (value) CFRelease(value);
    id read = attribute(element, kAXSelectedTextRangeAttribute);
    if (set != kAXErrorSuccess || !read || !AXValueGetValue((__bridge AXValueRef)read, kAXValueCFRangeType, &now) || now.location != location || now.length != 0) return nil;
    return [NSString stringWithFormat:@"set AXSelectedTextRange={loc:%ld,len:0}%@", (long)location, note];
}
static NSDictionary *act(NSDictionary *event, NSRunningApplication *app, AXUIElementRef ax) {
    BOOL bg = [event[@"background"] boolValue];
    NSString *kind = event[@"kind"];
    pid_t pid = app.processIdentifier;
    NSDictionary *frame = event[@"frame"];
    CGPoint p = point(event[@"point"]);
    __attribute__((objc_precise_lifetime)) id focused = attribute(ax,kAXFocusedUIElementAttribute);
    AXUIElementRef focus = (__bridge AXUIElementRef)focused;
    id window = attribute(ax, kAXFocusedWindowAttribute);
    AXUIElementRef win = (__bridge AXUIElementRef)window;
    if (!safeWindow(win)) return failure(refused);
    BOOL keyboard = [kind isEqual:@"key"] || [kind isEqual:@"type"] || [kind isEqual:@"keydown"];
    if (bg) {
        if (app.active || !clearInput() || !sameWindow(win, frame[@"bounds"])) return failure(stale);
        NSDictionary *w = windows(kCGWindowListOptionIncludingWindow,[frame[@"resolvedWindowId"] unsignedIntValue]).firstObject;
        if ([w[@"kCGWindowOwnerPID"] intValue] != pid || windowNumber(win) != [frame[@"resolvedWindowId"] unsignedIntValue] || ![bounds(rect(w)) isEqual:frame[@"bounds"]]) return failure(stale);
        // Never post a global mouse event for a background request. Restrict AX
        // actions to a currently verified element of the captured window.
        AXUIElementRef hit = NULL;
        if (event[@"point"] && AXUIElementCopyElementAtPosition(ax,p.x,p.y,&hit) != kAXErrorSuccess) return failure(stale);
        __attribute__((objc_precise_lifetime)) id retained = CFBridgingRelease(hit);
        AXUIElementRef element = retained ? (__bridge AXUIElementRef)retained : focus;
        pid_t owner = 0;
        if (!element || AXUIElementGetPid(element,&owner) != kAXErrorSuccess || owner != pid || !safeElement(element) || ![attribute(element,kAXWindowAttribute) isEqual:window] || app.active || !clearInput()) return failure(stale);
        if (event[@"expected"] && ![elementIdentity(element) isEqual:event[@"expected"]]) return failure(stale);
        // Raw input goes through the helper; this verifies the same target first.
        if ([kind isEqual:@"check"]) return @{@"dispatch":@{@"outcome":@"ok",@"role":attribute(element,kAXRoleAttribute) ?: @"AXUnknown"}};
        AXError result = kAXErrorFailure;
        if ([kind isEqual:@"click"]) {
            if ([event[@"count"] intValue] != 1) return failure(refused);
            NSString *caret = placeCaret(element, p);
            if (caret) return acted(element, caret, YES);
            return AXUIElementPerformAction(element,kAXPressAction) == kAXErrorSuccess ? acted(element, @"AXPress", NO) : failure(refused);
        } else if ([kind isEqual:@"scroll"]) {
            __attribute__((objc_precise_lifetime)) id bar = attribute(element,kAXVerticalScrollBarAttribute);
            for (int depth=0; !bar && element && depth<12; depth++) {
                retained = attribute(element,kAXParentAttribute);
                element = (__bridge AXUIElementRef)retained;
                bar = attribute(element,kAXVerticalScrollBarAttribute);
            }
            AXUIElementRef scrollbar = (__bridge AXUIElementRef)bar;
            NSNumber *value = attribute(scrollbar,kAXValueAttribute);
            if (!value) return failure(refused);
            double next = fmax(0,fmin(1,value.doubleValue + [event[@"dy"] doubleValue] * 0.05));
            if (AXUIElementSetAttributeValue(scrollbar,kAXValueAttribute,(__bridge CFTypeRef)@(next)) != kAXErrorSuccess) return failure(refused);
            return acted(scrollbar, [NSString stringWithFormat:@"set scrollbar AXValue=%.2f", next], NO);
        } else if ([kind isEqual:@"focus"]) {
            result = AXUIElementSetAttributeValue(element,kAXFocusedAttribute,kCFBooleanTrue);
        } else if ([kind isEqual:@"type"]) {
            NSString *role = attribute(element,kAXRoleAttribute);
            if (![role isEqual:@"AXTextArea"] && ![role isEqual:@"AXTextField"]) return failure(refused);
            NSString *before = attribute(element,kAXValueAttribute);
            if (![before isKindOfClass:NSString.class]) return failure(refused);
            NSString *expected = event[@"text"];
            if ([event[@"replace"] boolValue]) {
                result = AXUIElementSetAttributeValue(element,kAXValueAttribute,(__bridge CFTypeRef)expected);
            } else {
                id value = attribute(element,kAXSelectedTextRangeAttribute);
                CFRange range;
                if (!value || !AXValueGetValue((__bridge AXValueRef)value,kAXValueCFRangeType,&range) ||
                    range.location < 0 || range.length < 0 || range.location > (CFIndex)before.length ||
                    range.length > (CFIndex)before.length-range.location ||
                    (range.length && ![event[@"overwriteExisting"] boolValue])) return failure(refused);
                expected = [before stringByReplacingCharactersInRange:NSMakeRange(range.location,range.length) withString:event[@"text"]];
                result = AXUIElementSetAttributeValue(element,kAXSelectedTextAttribute,(__bridge CFTypeRef)event[@"text"]);
            }
            if (result == kAXErrorSuccess && ![attribute(element,kAXValueAttribute) isEqual:expected]) return failure(refused);
        } else if ([kind isEqual:@"key"] && focus && CFEqual(element,focus)) {
            if (keyPair(pid,[event[@"code"] intValue],[event[@"flags"] unsignedLongLongValue],nil)) result = kAXErrorSuccess;
        }
        if (result != kAXErrorSuccess) return failure(refused);
        return @{@"dispatch":@{@"outcome":@"ok",@"role":attribute(element,kAXRoleAttribute) ?: @"AXUnknown"}};
    }
    if (keyboard) {
        if (!clearInput()) return failure(refused);
        if (!app.active || !focus || !safeElement(focus) || ![attribute(focus,kAXWindowAttribute) isEqual:window]) return failure(refused);
        if ([kind isEqual:@"keydown"]) {
            if (!keyEvent(pid,[event[@"code"] intValue],[event[@"flags"] unsignedLongLongValue],true)) return failure(refused);
            return @{@"pid":@(pid)};
        }
        NSString *text = event[@"text"];
        NSUInteger end = text ? text.length : [event[@"repeat"] unsignedIntegerValue];
        for (NSUInteger i=0; i<end;) {
            if (!app.active || !unlocked() || !clearInput() || ![attribute(ax,kAXFocusedUIElementAttribute) isEqual:focused] || ![attribute(ax,kAXFocusedWindowAttribute) isEqual:window]) return failure(refused);
            NSString *piece = nil;
            if (text) {
                NSRange range = [text rangeOfComposedCharacterSequenceAtIndex:i];
                if (range.length > 20) return failure(refused);
                piece = [text substringWithRange:range];
                i = NSMaxRange(range);
            } else { ++i; }
            if (!keyPair(pid,[event[@"code"] intValue],[event[@"flags"] unsignedLongLongValue],piece)) return failure(refused);
        }
        return @{};
    }
    NSDictionary *at = under(p);
    if ([at[@"kCGWindowOwnerPID"] intValue] != pid || [at[@"kCGWindowLayer"] intValue] != 0 || windowNumber(win) != [at[@"kCGWindowNumber"] unsignedIntValue] || !sameWindow(win,bounds(rect(at)))) return failure(refused);
    if ([kind isEqual:@"mousedown"]) {
        if (!screenOpen() || app.terminated || !mouseEvent(pid,kCGEventLeftMouseDown,p,[event[@"flags"] unsignedLongLongValue])) return failure(refused);
        return @{@"pid":@(pid)};
    }
    CGMouseButton button = [event[@"button"] unsignedIntValue];
    CGEventType down[] = {kCGEventLeftMouseDown,kCGEventRightMouseDown,kCGEventOtherMouseDown};
    CGEventType up[] = {kCGEventLeftMouseUp,kCGEventRightMouseUp,kCGEventOtherMouseUp};
    if (button > 2) return failure(refused);
    if ([kind isEqual:@"scroll"] || [kind isEqual:@"move"]) {
        CGEventRef e = [kind isEqual:@"scroll"] ? CGEventCreateScrollWheelEvent(NULL,kCGScrollEventUnitLine,2,-[event[@"dy"] intValue],-[event[@"dx"] intValue]) : CGEventCreateMouseEvent(NULL,kCGEventMouseMoved,p,0);
        if (!e) return failure(refused);
        CGEventSetLocation(e,p); CGEventPostToPid(pid,e); CFRelease(e);
        return @{};
    }
    BOOL drag = [kind isEqual:@"drag"];
    CGPoint start = p;
    if (drag) {
        if (event[@"start"]) start = point(event[@"start"]);
        else { CGEventRef cursor = CGEventCreate(NULL); if (!cursor) return failure(refused); start = CGEventGetLocation(cursor); CFRelease(cursor); }
        if (![under(start)[@"kCGWindowNumber"] isEqual:at[@"kCGWindowNumber"]]) return failure(refused);
    }
    for (int i=1; i <= (drag ? 1 : [event[@"count"] intValue]); i++) {
        if (![under(p)[@"kCGWindowNumber"] isEqual:at[@"kCGWindowNumber"]] || !screenOpen() || app.terminated) return failure(refused);
        CGEventRef a = CGEventCreateMouseEvent(NULL,down[button],start,button), b = CGEventCreateMouseEvent(NULL,up[button],p,button);
        CGEventRef move = drag ? CGEventCreateMouseEvent(NULL,kCGEventLeftMouseDragged,p,0) : NULL;
        if (!a || !b || (drag && !move)) { if (a) CFRelease(a); if (b) CFRelease(b); if (move) CFRelease(move); return failure(refused); }
        CGEventSetIntegerValueField(a,kCGMouseEventClickState,i); CGEventSetIntegerValueField(b,kCGMouseEventClickState,i);
        CGEventSetFlags(a,[event[@"flags"] unsignedLongLongValue]); CGEventSetFlags(b,[event[@"flags"] unsignedLongLongValue]);
        CGEventPostToPid(pid,a);
        if (move) { CGEventPostToPid(pid,move); CFRelease(move); }
        CGEventPostToPid(pid,b); CFRelease(a); CFRelease(b);
    }
    return @{};
}
// Releasing what an earlier call pressed goes to the process that got the
// press, wherever the pointer or focus is now; nothing new is pressed.
static NSDictionary *releaseHeld(NSDictionary *event) {
    pid_t pid = [event[@"pid"] intValue];
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    if (pid <= 0 || pid == getpid() || !app || app.terminated) return @{};
    BOOL done = [event[@"kind"] isEqual:@"keyup"]
        ? keyEvent(pid,[event[@"code"] intValue],[event[@"flags"] unsignedLongLongValue],false)
        : mouseEvent(pid,kCGEventLeftMouseUp,cursor(),0);
    return done ? @{} : failure(refused);
}
static NSDictionary *input(NSDictionary *event) {
    if ([event[@"kind"] isEqual:@"keyup"] || [event[@"kind"] isEqual:@"mouseup"]) return releaseHeld(event);
    BOOL bg = [event[@"background"] boolValue];
    NSString *kind = event[@"kind"];
    if (!screenOpen()) return failure(bg ? lockedText : refused);
    if (([kind isEqual:@"key"] || [kind isEqual:@"type"] || [kind isEqual:@"keydown"]) && IsSecureEventInputEnabled()) return failure(secureText);
    NSRunningApplication *app;
    NSMutableDictionary *located = nil;
    if (bg) {
        app = running(event[@"frame"][@"bundleId"]);
        if (app.processIdentifier != [event[@"frame"][@"pid"] intValue]) return failure(stale);
    } else {
        CGDirectDisplayID display = [event[@"frame"][@"displayId"] unsignedIntValue];
        CGRect area = CGDisplayBounds(display);
        if (CGRectIsEmpty(area) || ![event[@"frame"][@"bounds"] isEqual:bounds(area)]) return failure(refused);
        if ([event[@"kind"] isEqual:@"mousedown"]) {
            CGPoint at = cursor();
            if (!CGRectContainsPoint(area, at)) return failure(refused);
            located = [event mutableCopy];
            located[@"point"] = @[@(at.x), @(at.y)];
            event = located;
        }
        if (event[@"point"]) app = [NSRunningApplication runningApplicationWithProcessIdentifier:[under(point(event[@"point"]))[@"kCGWindowOwnerPID"] intValue]];
        else app = NSWorkspace.sharedWorkspace.frontmostApplication;
    }
    if (!app.bundleIdentifier || ![event[@"allowed"] containsObject:app.bundleIdentifier] || app.terminated || app.processIdentifier == getpid()) return failure(refused);
    AXUIElementRef ax = AXUIElementCreateApplication(app.processIdentifier);
    if (!ax) return failure(refused);
    AXUIElementSetMessagingTimeout(ax,0.5);
    NSDictionary *response = act(event,app,ax);
    CFRelease(ax);
    return response;
}
// 2.1.346 `prepareDisplay` (swift @315,057,456): before a full-screen action,
// hide every app with a window on the target display that is not granted.
// This terminal, Finder and Notification Center stay.
static NSDictionary *prepareDisplay(NSArray *allowed, NSString *host, id displayArg) {
    CGDirectDisplayID display = displayArg != NSNull.null ? [displayArg unsignedIntValue] : CGMainDisplayID();
    CGRect area = CGDisplayBounds(display);
    NSMutableSet *onDisplay = [NSMutableSet set];
    for (NSDictionary *w in windows(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, 0)) {
        if ([w[@"kCGWindowLayer"] intValue] == 0 && CGRectIntersectsRect(rect(w), area)) [onDisplay addObject:w[@"kCGWindowOwnerPID"]];
    }
    NSMutableArray *hidden = [NSMutableArray array];
    for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
        NSString *bid = app.bundleIdentifier;
        if (!bid || app.activationPolicy != NSApplicationActivationPolicyRegular || app.hidden || app.terminated
            || app.processIdentifier == getpid() || [allowed containsObject:bid] || [bid isEqual:host]
            || [bid isEqual:@"com.apple.finder"] || [app.localizedName isEqual:@"Notification Center"]
            || ![onDisplay containsObject:@(app.processIdentifier)]) continue;
        if ([app hide]) [hidden addObject:@{@"bundleId":bid, @"displayName":app.localizedName ?: @""}];
    }
    return @{@"hidden":hidden};
}
// 2.1.346 `resolveTargetDisplay(allowedBundleIds, preferredDisplayID,
// autoResolve)`: the display of the frontmost normal window of a granted app,
// else the preferred display while it is connected, else the main one.
static NSNumber *resolveDisplay(NSArray *allowed, id preferredArg, BOOL autoResolve) {
    CGDirectDisplayID active[32];
    uint32_t count = 0;
    CGDirectDisplayID preferred = CGMainDisplayID();
    if (preferredArg != NSNull.null && CGGetActiveDisplayList(32, active, &count) == kCGErrorSuccess) {
        for (uint32_t i = 0; i < count; i++) if (active[i] == [preferredArg unsignedIntValue]) preferred = active[i];
    }
    if (!autoResolve) return @(preferred);
    for (NSDictionary *w in windows(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, 0)) {
        if ([w[@"kCGWindowLayer"] intValue] != 0) continue;
        NSString *owner = [NSRunningApplication runningApplicationWithProcessIdentifier:[w[@"kCGWindowOwnerPID"] intValue]].bundleIdentifier;
        if (!owner || ![allowed containsObject:owner]) continue;
        CGRect frame = rect(w);
        CGDirectDisplayID found = 0;
        uint32_t hits = 0;
        if (CGGetDisplaysWithPoint(CGPointMake(CGRectGetMidX(frame), CGRectGetMidY(frame)), 1, &found, &hits) == kCGErrorSuccess && hits) return @(found);
    }
    return @(preferred);
}
static NSArray *displays(void) {
    NSMutableArray *out = [NSMutableArray array];
    for (NSScreen *screen in NSScreen.screens) {
        CGDirectDisplayID id = [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
        CGRect b = CGDisplayBounds(id);
        [out addObject:@{@"displayId":@(id), @"label":screen.localizedName ?: @"", @"width":@(b.size.width), @"height":@(b.size.height),
            @"originX":@(b.origin.x), @"originY":@(b.origin.y), @"isPrimary":flag(CGDisplayIsMain(id))}];
    }
    return out;
}

// Menu bar access by title. A title matches case-insensitively with trailing
// "…" / "..." ignored (2.1.346 `fe`).
static NSString *menuKey(NSString *title) {
    NSString *s = [title isKindOfClass:NSString.class] ? title : @"";
    for (;;) {
        NSString *next = [[s stringByReplacingOccurrencesOfString:@"\u2026" withString:@""] stringByReplacingOccurrencesOfString:@"..." withString:@""];
        if ([next isEqual:s]) break;
        s = next;
    }
    return [s stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].lowercaseString;
}
static NSString *axErrorName(AXError e) {
    switch (e) {
        case kAXErrorCannotComplete: return @"cannotComplete";
        case kAXErrorActionUnsupported: return @"actionUnsupported";
        case kAXErrorAttributeUnsupported: return @"attributeUnsupported";
        case kAXErrorNotImplemented: return @"notImplemented";
        case kAXErrorInvalidUIElement: return @"invalidUIElement";
        case kAXErrorAPIDisabled: return @"apiDisabled";
        default: return @"failure";
    }
}
static NSArray *menuChildren(AXUIElementRef item) {
    NSMutableArray *out = [NSMutableArray array];
    for (id menu in attribute(item, kAXChildrenAttribute) ?: @[]) {
        if (![attribute((__bridge AXUIElementRef)menu, kAXRoleAttribute) isEqual:@"AXMenu"]) continue;
        for (id child in attribute((__bridge AXUIElementRef)menu, kAXChildrenAttribute) ?: @[]) {
            NSString *title = attribute((__bridge AXUIElementRef)child, kAXTitleAttribute);
            if ([title isKindOfClass:NSString.class] && title.length) [out addObject:child];
        }
    }
    return out;
}
static NSString *titleOf(id element) {
    NSString *title = attribute((__bridge AXUIElementRef)element, kAXTitleAttribute);
    return [title isKindOfClass:NSString.class] ? title : @"";
}
static NSArray *titlesOf(NSArray *elements) {
    NSMutableArray *out = [NSMutableArray array];
    for (id e in elements) [out addObject:titleOf(e)];
    return out;
}
static id closest(NSArray *titles, NSString *wanted) {
    NSString *key = menuKey(wanted);
    for (NSString *t in titles) if ([menuKey(t) hasPrefix:key] || [key hasPrefix:menuKey(t)]) return t;
    for (NSString *t in titles) if ([menuKey(t) containsString:key]) return t;
    return NSNull.null;
}
static NSDictionary *menuAnswer(NSString *outcome, id reason, NSArray *items, NSArray *states, NSArray *searched, id closestMatch, id pressed, id axError) {
    return @{@"outcome":outcome, @"reasonCode":reason ?: NSNull.null, @"items":items ?: @[], @"itemStates":states ?: @[], @"searched":searched ?: @[],
        @"closestMatch":closestMatch ?: NSNull.null, @"pressedTitle":pressed ?: NSNull.null, @"axError":axError ?: NSNull.null};
}
static NSArray *itemStates(NSArray *items) {
    NSMutableArray *out = [NSMutableArray array];
    for (id item in items) {
        NSMutableArray *states = [NSMutableArray array];
        NSString *mark = attribute((__bridge AXUIElementRef)item, kAXMenuItemMarkCharAttribute);
        if ([mark isEqual:@"\u2713"] || [mark isEqual:@"\u2714"]) [states addObject:@"checked"];
        else if ([mark isEqual:@"-"] || [mark isEqual:@"\u2013"]) [states addObject:@"mixed"];
        if ([attribute((__bridge AXUIElementRef)item, kAXEnabledAttribute) isEqual:@NO]) [states addObject:@"disabled"];
        [out addObject:states];
    }
    return out;
}
static NSDictionary *menu(NSString *bid, NSString *mode, NSArray *path) {
    NSRunningApplication *app = running(bid);
    if (!app || app.terminated || app.processIdentifier == getpid()) return failure(refused);
    AXUIElementRef ax = AXUIElementCreateApplication(app.processIdentifier);
    if (!ax) return failure(refused);
    AXUIElementSetMessagingTimeout(ax, 1.0);
    id bar = attribute(ax, kAXMenuBarAttribute);
    CFRelease(ax);
    NSArray *level = attribute((__bridge AXUIElementRef)bar, kAXChildrenAttribute);
    if (!bar || !level.count) return menuAnswer(@"unsupported", @"menu_bar", nil, nil, nil, nil, nil, nil);
    id appleMenu = level.firstObject;
    BOOL press = [mode isEqual:@"press"];
    NSMutableArray *current = [level mutableCopy];
    [current removeObject:appleMenu];
    id item = nil;
    for (NSUInteger i = 0; i < path.count; i++) {
        NSString *key = menuKey(path[i]);
        if (i == 0 && [key isEqual:menuKey(titleOf(appleMenu))]) return menuAnswer(@"unsupported", @"system_menu", nil, nil, nil, nil, nil, nil);
        if ([key isEqual:@"services"]) return menuAnswer(@"unsupported", @"services_menu", nil, nil, nil, nil, nil, nil);
        if ([key isEqual:@"share"]) return menuAnswer(@"unsupported", @"share_menu", nil, nil, nil, nil, nil, nil);
        item = nil;
        for (id candidate in current) if ([menuKey(titleOf(candidate)) isEqual:key]) { item = candidate; break; }
        NSArray *titles = titlesOf(current);
        if (!item) return menuAnswer(@"unsupported", @"menu_item_not_found", nil, nil, titles, closest(titles, path[i]), nil, nil);
        if (i + 1 < path.count || !press) current = [menuChildren((__bridge AXUIElementRef)item) mutableCopy];
    }
    if (!press) return menuAnswer(@"ok", nil, titlesOf(current), itemStates(current), nil, nil, nil, nil);
    if (!item) return menuAnswer(@"unsupported", @"menu_item_not_found", nil, nil, titlesOf(current), nil, nil, nil);
    NSArray *below = menuChildren((__bridge AXUIElementRef)item);
    if (below.count) return menuAnswer(@"unsupported", @"path_ends_at_submenu", nil, nil, titlesOf(below), nil, nil, nil);
    NSString *leaf = menuKey(titleOf(item));
    if ([leaf isEqual:@"hide others"] || [leaf isEqual:@"show all"]) return menuAnswer(@"unsupported", @"other_apps_windows", nil, nil, nil, nil, nil, nil);
    if ([leaf containsString:@"dictation"]) return menuAnswer(@"unsupported", @"dictation_item", nil, nil, nil, nil, nil, nil);
    NSString *cmdChar = [attribute((__bridge AXUIElementRef)item, kAXMenuItemCmdCharAttribute) description].lowercaseString;
    NSNumber *cmdMods = attribute((__bridge AXUIElementRef)item, kAXMenuItemCmdModifiersAttribute);
    if (cmdChar.length == 1 && [@"xcvza" containsString:cmdChar] && (!cmdMods || cmdMods.intValue == 0 || cmdMods.intValue == 1))
        return menuAnswer(@"unsupported", @"clipboard_menu_item", nil, nil, nil, nil, nil, nil);
    if ([attribute((__bridge AXUIElementRef)item, kAXEnabledAttribute) isEqual:@NO]) return menuAnswer(@"unsupported", @"menu_item_disabled", nil, nil, nil, nil, nil, nil);
    if (!screenOpen()) return failure(lockedText);
    AXError pressed = AXUIElementPerformAction((__bridge AXUIElementRef)item, kAXPressAction);
    if (pressed != kAXErrorSuccess) return menuAnswer(@"unsupported", @"menu_press_failed", nil, nil, @[], nil, nil, axErrorName(pressed));
    return menuAnswer(@"ok", nil, nil, nil, nil, nil, titleOf(item), nil);
}

// ---- app-cu-helper: raw input to one window of one process --------------
// These run only inside `--computer-use-helper`. Rust validates parameters
// and resolves key names; nothing here reads a grant or prompts for TCC.
static NSDictionary *helperProbe(void) {
    ensureWindowServer();
    NSArray *names = @[@"CGEventSetWindowLocation", @"CGSCopySpacesForWindows", @"CGSMainConnectionID", @"GetProcessForPID", @"SLEventPostToPid",
        @"SLEventSetAuthenticationMessage", @"SLEventSetIntegerValueField", @"SLPSPostEventRecordTo", @"SLPSSetFrontProcessWithOptions",
        @"SLSCopyWindowsWithOptionsAndTags", @"SLSDisableUpdate", @"SLSEventAuthenticationMessage_factorySelector", @"SLSGetActiveSpace",
        @"SLSGetConnectionPSN", @"SLSGetWindowOwner", @"SLSReenableUpdate", @"_AXUIElementGetWindow", @"_SLPSGetFrontProcess",
        @"class_respondsToSelector", @"objc_getClass", @"objc_getMetaClass", @"objc_msgSend", @"sel_registerName"];
    (void)skylight("SLEventPostToPid");
    Class message = NSClassFromString(@"SLSEventAuthenticationMessage");
    BOOL factory = message && [message respondsToSelector:NSSelectorFromString(@"messageWithEventRecord:pid:version:")];
    NSMutableDictionary *symbols = [NSMutableDictionary dictionary];
    for (NSString *name in names) {
        BOOL present = [name isEqual:@"SLSEventAuthenticationMessage_factorySelector"] ? factory : skylight(name.UTF8String) != NULL;
        symbols[name] = flag(present);
    }
    BOOL (^has)(NSArray *) = ^BOOL(NSArray *wanted) {
        for (NSString *n in wanted) if (![symbols[n] boolValue]) return NO;
        return YES;
    };
    BOOL sky = has(@[@"SLEventPostToPid", @"SLEventSetIntegerValueField", @"CGEventSetWindowLocation", @"SLSGetWindowOwner", @"SLSCopyWindowsWithOptionsAndTags"]);
    return @{@"skylight":flag(sky), @"skylightVerified":flag(sky && mainConnection() != 0),
        @"authEnvelope":flag(has(@[@"SLEventSetAuthenticationMessage", @"SLSEventAuthenticationMessage_factorySelector"])),
        @"focusWithoutRaise":flag(has(@[@"SLPSPostEventRecordTo", @"GetProcessForPID", @"_SLPSGetFrontProcess", @"SLPSSetFrontProcessWithOptions"])),
        @"axGetWindow":symbols[@"_AXUIElementGetWindow"], @"axTrusted":flag(AXIsProcessTrusted()),
        @"os":NSProcessInfo.processInfo.operatingSystemVersionString, @"symbols":symbols};
}
static NSDictionary *ownedWindow(pid_t pid, CGWindowID wid) {
    if (pid <= 0 || !wid) return nil;
    NSDictionary *w = windows(kCGWindowListOptionIncludingWindow, wid).firstObject;
    return [w[@"kCGWindowNumber"] unsignedIntValue] == wid && [w[@"kCGWindowOwnerPID"] intValue] == pid ? w : nil;
}
static BOOL axMinimized(pid_t pid, CGWindowID wid) {
    for (id win in axWindows([NSRunningApplication runningApplicationWithProcessIdentifier:pid]))
        if (windowNumber((__bridge AXUIElementRef)win) == wid) return [attribute((__bridge AXUIElementRef)win, kAXMinimizedAttribute) boolValue];
    return NO;
}
// Events go to the process, aimed at the window by number, so the user's
// pointer, focus and frontmost app stay where they are.
static void postToWindow(pid_t pid, CGWindowID wid, CGEventRef e, CGPoint local) {
    void (*setLocation)(CGEventRef, CGPoint) = skylight("CGEventSetWindowLocation");
    void (*postToPid)(pid_t, CGEventRef) = skylight("SLEventPostToPid");
    CGEventSetIntegerValueField(e, kCGMouseEventWindowUnderMousePointer, wid);
    CGEventSetIntegerValueField(e, kCGMouseEventWindowUnderMousePointerThatCanHandleThisEvent, wid);
    if (setLocation) setLocation(e, local);
    if (postToPid) postToPid(pid, e); else CGEventPostToPid(pid, e);
}
static BOOL rawMouse(pid_t pid, CGWindowID wid, CGRect frame, CGEventType type, CGMouseButton button, CGPoint local, int64_t clicks, CGEventFlags flags) {
    CGPoint global = CGPointMake(frame.origin.x + local.x, frame.origin.y + local.y);
    CGEventRef e = CGEventCreateMouseEvent(NULL, type, global, button);
    if (!e) return NO;
    CGEventSetIntegerValueField(e, kCGMouseEventClickState, clicks);
    CGEventSetFlags(e, flags);
    postToWindow(pid, wid, e, local);
    CFRelease(e);
    return YES;
}
static CGPoint pointOf(NSDictionary *p) { return CGPointMake([p[@"x"] doubleValue], [p[@"y"] doubleValue]); }
static NSDictionary *rawDispatch(NSDictionary *p) {
    ensureWindowServer();
    NSString *kind = p[@"kind"];
    if (([kind isEqual:@"key"] && !p[@"keyCode"]) || ([kind isEqual:@"type"] && ![p[@"text"] isKindOfClass:NSString.class])
        || ([kind isEqual:@"scroll"] && !p[@"dx"] && !p[@"dy"]) || ([kind isEqual:@"drag"] && !p[@"toWinLocalPt"] && ![p[@"viaWinLocalPts"] count]))
        return @{@"code":@"invalid_params"};
    pid_t pid = [p[@"pid"] intValue];
    CGWindowID wid = [p[@"windowId"] unsignedIntValue];
    NSDictionary *w = ownedWindow(pid, wid);
    NSRunningApplication *app = w ? [NSRunningApplication runningApplicationWithProcessIdentifier:pid] : nil;
    if (!w || !app || app.terminated || pid == getpid()) return @{@"code":@"window_gone"};
    if (!AXIsProcessTrusted()) return @{@"code":@"permission_denied"};
    if (app.hidden) return @{@"code":@"app_hidden"};
    if (axMinimized(pid, wid)) return @{@"code":@"window_minimized"};
    if (![w[@"kCGWindowIsOnscreen"] boolValue]) return @{@"code":@"off_space"};
    BOOL keyboard = [kind isEqual:@"key"] || [kind isEqual:@"type"];
    if (keyboard && IsSecureEventInputEnabled()) return @{@"code":@"secure_input_active"};
    CGRect frame = rect(w);
    CGPoint at = pointOf(p[@"winLocalPt"]);
    CGEventFlags flags = [p[@"flags"] unsignedLongLongValue];
    NSMutableDictionary *out = [@{@"delivered":@YES, @"path":@"skylight"} mutableCopy];
    if ([kind isEqual:@"hover"]) {
        rawMouse(pid, wid, frame, kCGEventMouseMoved, kCGMouseButtonLeft, at, 0, flags);
    } else if ([kind isEqual:@"click"] || [kind isEqual:@"rclick"] || [kind isEqual:@"mclick"]) {
        NSString *b = p[@"button"] ?: ([kind isEqual:@"rclick"] ? @"right" : [kind isEqual:@"mclick"] ? @"middle" : @"left");
        CGMouseButton button = [b isEqual:@"right"] ? kCGMouseButtonRight : [b isEqual:@"middle"] ? kCGMouseButtonCenter : kCGMouseButtonLeft;
        CGEventType down = button == kCGMouseButtonRight ? kCGEventRightMouseDown : button == kCGMouseButtonCenter ? kCGEventOtherMouseDown : kCGEventLeftMouseDown;
        CGEventType up = button == kCGMouseButtonRight ? kCGEventRightMouseUp : button == kCGMouseButtonCenter ? kCGEventOtherMouseUp : kCGEventLeftMouseUp;
        int64_t count = MAX(1, MIN(3, [p[@"count"] intValue] ?: 1));
        for (int64_t i = 1; i <= count; i++) {
            if (!rawMouse(pid, wid, frame, down, button, at, i, flags) || !rawMouse(pid, wid, frame, up, button, at, i, flags)) return @{@"code":@"internal"};
        }
    } else if ([kind isEqual:@"drag"]) {
        NSMutableArray *points = [NSMutableArray arrayWithObject:p[@"winLocalPt"]];
        [points addObjectsFromArray:p[@"viaWinLocalPts"] ?: @[]];
        if (p[@"toWinLocalPt"]) [points addObject:p[@"toWinLocalPt"]];
        rawMouse(pid, wid, frame, kCGEventLeftMouseDown, kCGMouseButtonLeft, at, 1, flags);
        for (NSUInteger i = 1; i < points.count; i++) {
            usleep(16000);
            rawMouse(pid, wid, frame, kCGEventLeftMouseDragged, kCGMouseButtonLeft, pointOf(points[i]), 1, flags);
        }
        rawMouse(pid, wid, frame, kCGEventLeftMouseUp, kCGMouseButtonLeft, pointOf(points.lastObject), 1, flags);
    } else if ([kind isEqual:@"scroll"]) {
        int32_t dy = (int32_t)lround([p[@"dy"] doubleValue]), dx = (int32_t)lround([p[@"dx"] doubleValue]);
        uint32_t ticks = MAX(1u, [p[@"ticks"] unsignedIntValue]);
        for (uint32_t i = 0; i < ticks; i++) {
            CGEventRef e = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, dy, dx);
            if (!e) return @{@"code":@"internal"};
            CGEventSetLocation(e, CGPointMake(frame.origin.x + at.x, frame.origin.y + at.y));
            postToWindow(pid, wid, e, at);
            CFRelease(e);
        }
    } else if ([kind isEqual:@"key"]) {
        CGKeyCode code = [p[@"keyCode"] unsignedShortValue];
        for (int down = 1; down >= 0; down--) {
            CGEventRef e = CGEventCreateKeyboardEvent(NULL, code, down);
            if (!e) return @{@"code":@"internal"};
            CGEventSetFlags(e, flags);
            postToWindow(pid, wid, e, at);
            CFRelease(e);
        }
    } else if ([kind isEqual:@"type"]) {
        NSString *text = p[@"text"];
        double budget = p[@"typeBudgetMs"] ? [p[@"typeBudgetMs"] doubleValue] / 1000 : DBL_MAX;
        NSTimeInterval start = NSProcessInfo.processInfo.systemUptime;
        NSUInteger delivered = 0;
        for (NSUInteger i = 0; i < text.length;) {
            if (NSProcessInfo.processInfo.systemUptime - start > budget) { out[@"code"] = @"type_budget_exhausted"; break; }
            if (IsSecureEventInputEnabled()) { out[@"code"] = @"secure_input_active"; break; }
            NSRange range = [text rangeOfComposedCharacterSequenceAtIndex:i];
            UniChar chars[32];
            NSUInteger length = MIN(range.length, (NSUInteger)32);
            [text getCharacters:chars range:NSMakeRange(range.location, length)];
            BOOL newline = length == 1 && (chars[0] == '\n' || chars[0] == '\r');
            for (int down = 1; down >= 0; down--) {
                CGEventRef e = CGEventCreateKeyboardEvent(NULL, newline ? kVK_Return : 0, down);
                if (!e) return @{@"code":@"internal"};
                if (!newline) CGEventKeyboardSetUnicodeString(e, length, chars);
                postToWindow(pid, wid, e, at);
                CFRelease(e);
            }
            delivered++;
            i = NSMaxRange(range);
        }
        out[@"charsDelivered"] = @(delivered);
        if (out[@"code"]) out[@"delivered"] = flag(delivered > 0);
    }
    return out;
}
// A key-window record makes the window key inside its app without raising it
// or activating the app (the app's own key-window state, not the user's).
static BOOL keyWindowRecord(pid_t pid, CGWindowID wid, uint8_t phase) {
    OSStatus (*psnFor)(pid_t, ProcessSerialNumber *) = skylight("GetProcessForPID");
    CGError (*post)(ProcessSerialNumber *, uint8_t *) = skylight("SLPSPostEventRecordTo");
    ProcessSerialNumber psn = {0, 0};
    if (!psnFor || !post || psnFor(pid, &psn) != noErr) return NO;
    uint8_t bytes[0xf8] = {0};
    bytes[0x04] = 0xf8;
    bytes[0x08] = phase;
    bytes[0x3a] = 0x10;
    memcpy(bytes + 0x3c, &wid, sizeof(uint32_t));
    memset(bytes + 0x20, 0xff, 0x10);
    return post(&psn, bytes) == kCGErrorSuccess;
}
static BOOL windowIsKey(pid_t pid, CGWindowID wid) {
    AXUIElementRef ax = AXUIElementCreateApplication(pid);
    if (!ax) return NO;
    AXUIElementSetMessagingTimeout(ax, 0.25);
    id focused = attribute(ax, kAXFocusedWindowAttribute);
    CFRelease(ax);
    return windowNumber((__bridge AXUIElementRef)focused) == wid;
}
static NSMutableSet *spoofed(void) {
    static NSMutableSet *held;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ held = [NSMutableSet set]; });
    return held;
}
static NSDictionary *keyWindowSpoof(NSDictionary *p) {
    ensureWindowServer();
    pid_t pid = [p[@"pid"] intValue];
    CGWindowID wid = [p[@"windowId"] unsignedIntValue];
    NSString *key = [NSString stringWithFormat:@"%d:%u", pid, wid];
    NSString *phase = p[@"phase"];
    BOOL held = [spoofed() containsObject:key];
    if ([phase isEqual:@"begin"]) {
        if (!ownedWindow(pid, wid)) return @{@"applied":@NO, @"skipReason":@"owner_mismatch_or_gone"};
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == pid) return @{@"applied":@NO, @"skipReason":@"user_is_in_the_app"};
        if (CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventKeyDown) < 0.5) return @{@"applied":@NO, @"skipReason":@"user_actively_typing"};
        if (!keyWindowRecord(pid, wid, 0x01) || !keyWindowRecord(pid, wid, 0x02)) return @{@"applied":@NO, @"skipReason":@"key_window_unconfirmed"};
        if (!windowIsKey(pid, wid)) return @{@"applied":@NO, @"skipReason":@"key_window_unconfirmed"};
        [spoofed() addObject:key];
        return @{@"applied":@YES};
    }
    if ([phase isEqual:@"check"]) {
        if (!held) return @{@"applied":@NO, @"skipReason":@"not_held"};
        return windowIsKey(pid, wid) ? @{@"applied":@YES} : @{@"applied":@NO, @"skipReason":@"key_window_unconfirmed"};
    }
    if (!held) return @{@"applied":@NO};
    if ([phase isEqual:@"repair"]) return @{@"applied":flag(keyWindowRecord(pid, wid, 0x01) && keyWindowRecord(pid, wid, 0x02)), @"activated":@NO};
    [spoofed() removeObject:key];
    return @{@"applied":@YES, @"endedByHelperAtEpochMs":@((long long)(NSDate.date.timeIntervalSince1970 * 1000))};
}
static NSDictionary *bringToActiveSpace(NSDictionary *p) {
    ensureWindowServer();
    pid_t pid = [p[@"pid"] intValue];
    CGWindowID wid = [p[@"windowId"] unsignedIntValue];
    if (!ownedWindow(pid, wid)) return @{@"moved":@NO, @"alreadyHere":@NO, @"code":@"owner_mismatch"};
    uint64_t here = activeSpace();
    if (!here) return @{@"moved":@NO, @"alreadyHere":@NO, @"code":@"spi_unavailable"};
    if ([windowSpaces(wid) containsObject:@(here)]) return @{@"moved":@NO, @"alreadyHere":@YES};
    if ([p[@"dryRun"] boolValue]) return @{@"moved":@NO, @"alreadyHere":@NO};
    void (*move)(SLConnection, CFArrayRef, uint64_t) = skylight("SLSMoveWindowsToManagedSpace");
    if (!move) return @{@"moved":@NO, @"alreadyHere":@NO, @"code":@"spi_unavailable"};
    move(mainConnection(), (__bridge CFArrayRef)@[@(wid)], here);
    for (int i = 0; i < 20 && ![windowSpaces(wid) containsObject:@(here)]; i++) usleep(25000);
    return [windowSpaces(wid) containsObject:@(here)] ? @{@"moved":@YES, @"alreadyHere":@NO} : @{@"moved":@NO, @"alreadyHere":@NO, @"code":@"spi_unavailable"};
}
// A covered Chromium window stops drawing; one pointer move over its title
// bar restarts its compositor without a click.
static NSDictionary *wakeCompositor(NSDictionary *p) {
    ensureWindowServer();
    pid_t pid = [p[@"pid"] intValue];
    CGWindowID wid = [p[@"windowId"] unsignedIntValue];
    NSDictionary *w = ownedWindow(pid, wid);
    if (!w || pid == getpid()) return @{@"woke":@NO};
    return @{@"woke":flag(rawMouse(pid, wid, rect(w), kCGEventMouseMoved, kCGMouseButtonLeft, CGPointMake(1, 1), 0, 0))};
}
static NSDictionary *keyFocusRefusal(void) {
    if (IsSecureEventInputEnabled()) return @{@"refusal":@"secure_input_active"};
    if (CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventKeyDown) < 0.5) return @{@"refusal":@"user_actively_typing"};
    return @{};
}

// ---- Escape kill switch ----------------------------------------------------
// An active tap passes every event through unchanged. It is created only when
// Accessibility is already trusted, so it never asks for another permission.
static CFMachPortRef escapeTap;
static CFRunLoopRef escapeLoop;
static void (*escapeHandler)(const char *frontmost);
static _Atomic double ownEscapeAt;
static CGEventRef escapeEvent(CGEventTapProxy proxy, CGEventType type, CGEventRef event, void *info) {
    (void)proxy; (void)info;
    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        if (escapeTap) CGEventTapEnable(escapeTap, true);
        return event;
    }
    CGEventFlags mods = kCGEventFlagMaskCommand | kCGEventFlagMaskControl | kCGEventFlagMaskAlternate | kCGEventFlagMaskShift;
    if (type == kCGEventKeyDown && CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) == kVK_Escape
        && !CGEventGetIntegerValueField(event, kCGKeyboardEventAutorepeat) && !(CGEventGetFlags(event) & mods)
        && NSProcessInfo.processInfo.systemUptime - ownEscapeAt >= 0.5 && escapeHandler) {
        @autoreleasepool { escapeHandler(NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier.UTF8String ?: ""); }
    }
    return event;
}
bool cu_escape_register(void (*handler)(const char *frontmost)) {
    @synchronized (NSProcessInfo.processInfo) {
        if (escapeTap) return true;
        if (!AXIsProcessTrusted()) return false;
        escapeHandler = handler;
        CFMachPortRef tap = CGEventTapCreate(kCGSessionEventTap, kCGHeadInsertEventTap, kCGEventTapOptionDefault, CGEventMaskBit(kCGEventKeyDown), escapeEvent, NULL);
        if (!tap) return false;
        escapeTap = tap;
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        [NSThread detachNewThreadWithBlock:^{
            CFRunLoopSourceRef source = CFMachPortCreateRunLoopSource(NULL, tap, 0);
            escapeLoop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(escapeLoop, source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            dispatch_semaphore_signal(ready);
            CFRunLoopRun();
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
            CFRelease(source);
            CFMachPortInvalidate(tap);
            CFRelease(tap);
        }];
        dispatch_semaphore_wait(ready, DISPATCH_TIME_FOREVER);
        return true;
    }
}
void cu_escape_unregister(void) {
    @synchronized (NSProcessInfo.processInfo) {
        if (!escapeTap) return;
        CGEventTapEnable(escapeTap, false);
        escapeTap = NULL;
        CFRunLoopStop(escapeLoop);
        escapeLoop = NULL;
    }
}
void cu_escape_expected(void) { ownEscapeAt = NSProcessInfo.processInfo.systemUptime; }

static id invoke(NSString *method, id args) {
    ensureWindowServer();
    if ([method isEqual:@"apps.listInstalledWithRunning"]) return inventory();
    if ([method isEqual:@"helper.warm"]) {
        (void)skylight("SLEventPostToPid");
        (void)mainConnection();
        (void)NSProcessInfo.processInfo.operatingSystemVersionString;
        return @{};
    }
    if ([method isEqual:@"helper.probe"]) return helperProbe();
    if ([method isEqual:@"helper.dispatchRaw"]) return rawDispatch(args);
    if ([method isEqual:@"helper.keyWindowSpoof"]) return keyWindowSpoof(args);
    if ([method isEqual:@"helper.bringWindowToActiveSpace"]) return bringToActiveSpace(args);
    if ([method isEqual:@"helper.wakeChromiumCompositor"]) return wakeCompositor(args);
    if ([method isEqual:@"helper.keyFocusTransferRefusal"]) return keyFocusRefusal();
    if ([method isEqual:@"apps.unhide"]) {
        for (NSString *bid in args) {
            for (NSRunningApplication *app in [NSRunningApplication runningApplicationsWithBundleIdentifier:bid]) if (app.hidden) [app unhide];
        }
        return @{};
    }
    if ([method isEqual:@"apps.runningName"]) {
        NSRunningApplication *app = [NSRunningApplication runningApplicationsWithBundleIdentifier:args[0]].firstObject;
        return @{@"displayName":app.localizedName ?: @""};
    }
    if (!AXIsProcessTrusted() || !CGPreflightScreenCaptureAccess()) return failure(refused);
    if ([method isEqual:@"display.listAll"]) return displays();
    if ([method isEqual:@"apps.prepareDisplay"]) return prepareDisplay(args[0], args[1], args[2]);
    if ([method isEqual:@"cursor.position"]) { CGPoint p = cursor(); return @{@"x":@(p.x), @"y":@(p.y)}; }
    if ([method isEqual:@"clipboard.read"]) return @{@"text":[NSPasteboard.generalPasteboard stringForType:NSPasteboardTypeString] ?: @""};
    if ([method isEqual:@"clipboard.write"]) {
        if (!unlocked()) return failure(refused);
        [NSPasteboard.generalPasteboard clearContents];
        return [NSPasteboard.generalPasteboard setString:args[0] forType:NSPasteboardTypeString] ? @{} : failure(refused);
    }
    if ([method isEqual:@"appScoped.menu"]) return menu(args[0], args[1], args[2]);
    if ([method isEqual:@"apps.frontmost"]) return @{@"bundleId":NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier ?: @""};
    if ([method isEqual:@"appScoped.windowOwner"]) {
        NSDictionary *w = windows(kCGWindowListOptionIncludingWindow, [args[0] unsignedIntValue]).firstObject;
        NSRunningApplication *owner = [NSRunningApplication runningApplicationWithProcessIdentifier:[w[@"kCGWindowOwnerPID"] intValue]];
        if ([w[@"kCGWindowNumber"] unsignedIntValue] != [args[0] unsignedIntValue] || !owner.bundleIdentifier) return @{};
        return @{@"bundleId":owner.bundleIdentifier, @"pid":@(owner.processIdentifier)};
    }
    if ([method isEqual:@"apps.open"]) return screenOpen() ? openApp(args[0],[args[1] boolValue]) : failure(refused);
    if ([method isEqual:@"appScoped.listWindows"]) return listWindows(running(args[0]));
    BOOL single = [method isEqual:@"appScoped.captureWindow"] || [method isEqual:@"appScoped.zoomWindow"];
    if (single || [method isEqual:@"screenshot.captureExcluding"] || [method isEqual:@"screenshot.captureRegion"]) {
        // @available needs compiler-rt's __isPlatformVersionAtLeast, which
        // rustc's link line does not include; ask the OS directly instead.
        NSOperatingSystemVersion sonoma = {14, 0, 0};
        if (![NSProcessInfo.processInfo isOperatingSystemAtLeastVersion:sonoma]) return failure(@"Requires macOS 14.0");
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
        return capture(args,single);
#pragma clang diagnostic pop
    }
    if ([method isEqual:@"input"] || [method isEqual:@"appScoped.probe"]) return input(args);
    return failure(refused);
}
char *cu_invoke(const unsigned char *bytes, size_t len) {
    @autoreleasepool {
        @try {
            NSArray *request = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:bytes length:len] options:0 error:nil];
            id response = invoke(request[0],request[1]);
            NSData *data = [NSJSONSerialization dataWithJSONObject:response options:0 error:nil];
            return data ? strndup(data.bytes,data.length) : NULL;
        } @catch (NSException *exception) { return NULL; }
    }
}
