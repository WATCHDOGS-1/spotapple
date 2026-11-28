#import <ApplicationServices/ApplicationServices.h>
#import <Cocoa/Cocoa.h>
#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static dispatch_queue_t g_osa_queue = nil;
static NSAppleScript *g_script_pause = nil;
static NSAppleScript *g_script_resume = nil;
static NSAppleScript *g_script_next_play = nil;
static NSAppleScript *g_script_status = nil;

static void ensure_osa_init(void) {
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0
        );
        g_osa_queue = dispatch_queue_create("com.spotapple.applescript", attr);
    });
}

static NSAppleScript *compile_cached(NSAppleScript * __strong *slot, NSString *src) {
    if (!*slot) {
        NSAppleScript *s = [[NSAppleScript alloc] initWithSource:src];
        NSDictionary *err = nil;
        [s compileAndReturnError:&err];
        *slot = s;
    }
    return *slot;
}

static char *exec_script_sync(NSAppleScript *script, char **err_out) {
    NSDictionary *err = nil;
    NSAppleEventDescriptor *res = [script executeAndReturnError:&err];
    if (err) {
        if (err_out) {
            NSString *msg = err[NSAppleScriptErrorMessage] ?: [err description];
            *err_out = strdup([msg UTF8String]);
        }
        return NULL;
    }
    NSString *str = [res stringValue] ?: @"";
    return strdup([str UTF8String]);
}

char *spotapple_osa_run_source(const char *source_utf8, char **err_out) {
    if (!source_utf8) return NULL;
    ensure_osa_init();
    __block char *out = NULL;
    __block char *err_str = NULL;
    NSString *src = [NSString stringWithUTF8String:source_utf8];
    dispatch_sync(g_osa_queue, ^{
        @autoreleasepool {
            NSAppleScript *script = [[NSAppleScript alloc] initWithSource:src];
            out = exec_script_sync(script, &err_str);
        }
    });
    if (err_out) *err_out = err_str;
    else if (err_str) free(err_str);
    return out;
}

char *spotapple_osa_cached(int32_t kind, char **err_out) {
    ensure_osa_init();
    __block char *out = NULL;
    __block char *err_str = NULL;
    dispatch_sync(g_osa_queue, ^{
        @autoreleasepool {
            NSAppleScript *script = nil;
            switch (kind) {
                case 1:
                    script = compile_cached(&g_script_pause,
                        @"tell application \"Music\" to if player state is playing then pause");
                    break;
                case 2:
                    script = compile_cached(&g_script_resume,
                        @"tell application \"Music\" to if player state is not playing then play");
                    break;
                case 3:
                    script = compile_cached(&g_script_next_play,
                        @"tell application \"Music\"\n"
                        @"    next track\n"
                        @"    if player state is not playing then play\n"
                        @"end tell");
                    break;
                case 4:
                    script = compile_cached(&g_script_status,
                        @"tell application \"Music\"\n"
                        @"    set playerState to (player state as text)\n"
                        @"    if playerState is \"stopped\" then\n"
                        @"        return \"stopped\" & tab & \"\" & tab & \"0\"\n"
                        @"    end if\n"
                        @"    set trackName to \"\"\n"
                        @"    try\n"
                        @"        set trackName to (name of current track as text)\n"
                        @"    end try\n"
                        @"    set playerPos to 0\n"
                        @"    try\n"
                        @"        set playerPos to player position\n"
                        @"    end try\n"
                        @"    return playerState & tab & trackName & tab & (playerPos as text)\n"
                        @"end tell");
                    break;
                default:
                    break;
            }
            if (script) {
                out = exec_script_sync(script, &err_str);
            }
        }
    });
    if (err_out) *err_out = err_str;
    else if (err_str) free(err_str);
    return out;
}

int32_t spotapple_music_pid(void) {
    @autoreleasepool {
        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.Music"];
        NSRunningApplication *first = [apps firstObject];
        return first ? (int32_t)first.processIdentifier : -1;
    }
}

bool spotapple_is_music_frontmost(void) {
    @autoreleasepool {
        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.Music"];
        NSRunningApplication *first = [apps firstObject];
        return first ? (bool)first.isActive : false;
    }
}

void spotapple_ensure_music_unhidden(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            NSArray<NSRunningApplication *> *apps =
                [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.Music"];
            NSRunningApplication *first = [apps firstObject];
            if (first && first.isHidden) {
                [first unhide];
            }
        }
    });
}

static void reactivate_app(NSRunningApplication *app) {
    if (!app || app.terminated) return;
    if (@available(macOS 14.0, *)) {
        [app activateWithOptions:0];
    } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
#pragma clang diagnostic pop
    }
}

@interface SpotAppleFocusGuardToken : NSObject
@property (nonatomic, strong) NSRunningApplication *prevApp;
@property (nonatomic, strong) id observer;
@end

@implementation SpotAppleFocusGuardToken
@end

void *spotapple_focus_guard_begin(void) {
    @autoreleasepool {
        NSWorkspace *ws = [NSWorkspace sharedWorkspace];
        NSRunningApplication *prev = ws.frontmostApplication;
        if (!prev || [prev.bundleIdentifier isEqualToString:@"com.apple.Music"]) {
            return NULL;
        }
        SpotAppleFocusGuardToken *tok = [[SpotAppleFocusGuardToken alloc] init];
        tok.prevApp = prev;
        __weak NSRunningApplication *weakPrev = prev;
        tok.observer = [[ws notificationCenter]
            addObserverForName:NSWorkspaceDidActivateApplicationNotification
                        object:nil
                         queue:[NSOperationQueue mainQueue]
                    usingBlock:^(NSNotification *note) {
                        NSRunningApplication *activated = note.userInfo[NSWorkspaceApplicationKey];
                        if ([activated.bundleIdentifier isEqualToString:@"com.apple.Music"]) {
                            reactivate_app(weakPrev);
                        }
                    }];
        return (void *)CFBridgingRetain(tok);
    }
}

void spotapple_focus_guard_end(void *raw_token) {
    if (!raw_token) return;
    @autoreleasepool {
        SpotAppleFocusGuardToken *tok = CFBridgingRelease(raw_token);
        NSWorkspace *ws = [NSWorkspace sharedWorkspace];
        if (tok.observer) {
            [[ws notificationCenter] removeObserver:tok.observer];
            tok.observer = nil;
        }
        NSRunningApplication *front = ws.frontmostApplication;
        if (front && [front.bundleIdentifier isEqualToString:@"com.apple.Music"] && tok.prevApp) {
            dispatch_async(dispatch_get_main_queue(), ^{
                reactivate_app(tok.prevApp);
            });
        }
    }
}

static void spotapple_tuck_main_music_window_if_misplaced(void);

bool spotapple_open_url_background(const char *url_utf8, bool restore_focus, char **err_out) {
    if (!url_utf8) return false;
    @autoreleasepool {
        NSString *urlStr = [NSString stringWithUTF8String:url_utf8];
        NSURL *url = urlStr ? [NSURL URLWithString:urlStr] : nil;
        if (!url) {
            if (err_out) *err_out = strdup("Invalid URL");
            return false;
        }
        NSWorkspace *ws = [NSWorkspace sharedWorkspace];
        NSURL *appURL = [ws URLForApplicationWithBundleIdentifier:@"com.apple.Music"];
        if (!appURL) {
            if (err_out) *err_out = strdup("Music.app bundle not found");
            return false;
        }

        void *guard = restore_focus ? spotapple_focus_guard_begin() : NULL;
        NSWorkspaceOpenConfiguration *cfg = [NSWorkspaceOpenConfiguration configuration];
        cfg.activates = NO;
        cfg.hides = NO;

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block bool ok = false;
        __block char *err_str = NULL;

        [ws openURLs:@[url]
            withApplicationAtURL:appURL
                   configuration:cfg
               completionHandler:^(NSRunningApplication *app, NSError *error) {
                   (void)app;
                   if (error) {
                       err_str = strdup([[error localizedDescription] UTF8String]);
                   } else {
                       ok = true;
                   }
                   dispatch_semaphore_signal(sem);
               }];

        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(800 * NSEC_PER_MSEC)));
        spotapple_tuck_main_music_window_if_misplaced();
        if (guard) {
            spotapple_focus_guard_end(guard);
        }
        if (err_out) *err_out = err_str;
        else if (err_str) free(err_str);
        return ok;
    }
}

bool spotapple_post_return_to_pid(int32_t pid) {
    if (pid <= 0) return false;
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateCombinedSessionState);
    if (!src) return false;
    CGEventRef down = CGEventCreateKeyboardEvent(src, (CGKeyCode)36, true);
    CGEventRef up = CGEventCreateKeyboardEvent(src, (CGKeyCode)36, false);
    if (!down || !up) {
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        CFRelease(src);
        return false;
    }
    uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    CGEventSetTimestamp(down, now);
    CGEventSetTimestamp(up, now + 10000000ULL);
    CGEventPostToPid((pid_t)pid, down);
    usleep(12000);
    CGEventPostToPid((pid_t)pid, up);
    CFRelease(down);
    CFRelease(up);
    CFRelease(src);
    return true;
}

typedef struct {
    int32_t spotify_x;
    int32_t spotify_y;
    int32_t spotify_w;
    int32_t spotify_h;
    int32_t mini_x;
    int32_t mini_y;
    int32_t mini_w;
    int32_t mini_h;
} SpotAppleLayout;

static SpotAppleLayout g_last_layout = {0};
static bool g_has_last_layout = false;

void spotapple_compute_side_by_side_layout(SpotAppleLayout *out) {
    if (!out) return;
    @autoreleasepool {
        __block CGRect visible = CGRectZero;
        __block CGFloat primaryHeight = 0.0;

        void (^readScreenBlock)(void) = ^{
            NSArray<NSScreen *> *screens = [NSScreen screens];
            NSScreen *primary = [screens firstObject];
            NSScreen *target = [NSScreen mainScreen] ?: primary;
            if (primary && target) {
                primaryHeight = primary.frame.size.height;
                visible = target.visibleFrame;
            }
        };

        if ([NSThread isMainThread]) {
            readScreenBlock();
        } else if (NSApp != nil && [NSApp isRunning]) {
            dispatch_sync(dispatch_get_main_queue(), readScreenBlock);
        }

        double vx = 0.0;
        double vy = 32.0;
        double vw = 1440.0;
        double vh = 860.0;

        if (visible.size.width > 400.0 && visible.size.height > 300.0 && primaryHeight > 0.0) {
            vx = visible.origin.x;
            vy = primaryHeight - (visible.origin.y + visible.size.height);
            vw = visible.size.width;
            vh = visible.size.height;
        } else {
            CGRect disp = CGDisplayBounds(CGMainDisplayID());
            if (disp.size.width > 400.0 && disp.size.height > 300.0) {
                vx = disp.origin.x;
                vy = disp.origin.y + 38.0;
                vw = disp.size.width;
                vh = disp.size.height - 46.0;
            }
        }

        const int32_t gap = 10;
        int32_t miniW = (int32_t)llround(fmax(340.0, fmin(440.0, vw * 0.28)));
        if (miniW > (int32_t)(vw * 0.42)) {
            miniW = (int32_t)llround(fmax(280.0, vw * 0.34));
        }
        int32_t spotifyW = (int32_t)llround(vw) - miniW - gap;
        if (spotifyW < 540 && (int32_t)llround(vw) > 900) {
            spotifyW = 540;
            miniW = (int32_t)llround(vw) - spotifyW - gap;
        }

        out->spotify_x = (int32_t)llround(vx);
        out->spotify_y = (int32_t)llround(vy);
        out->spotify_w = spotifyW;
        out->spotify_h = (int32_t)llround(vh);

        out->mini_x = out->spotify_x + out->spotify_w + gap;
        out->mini_y = out->spotify_y;
        out->mini_w = miniW;
        out->mini_h = (int32_t)llround(fmax(320.0, fmin(480.0, vh * 0.46)));
    }
}

static NSString *copy_ax_string_attr(AXUIElementRef el, CFStringRef attr) {
    if (!el) return nil;
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) {
        return nil;
    }
    NSString *out = nil;
    if (CFGetTypeID(val) == CFStringGetTypeID()) {
        out = [(__bridge NSString *)val copy];
    }
    CFRelease(val);
    return out;
}

static NSArray *copy_ax_array_attr(AXUIElementRef el, CFStringRef attr) {
    if (!el) return @[];
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) {
        return @[];
    }
    NSArray *out = @[];
    if (CFGetTypeID(val) == CFArrayGetTypeID()) {
        out = [(__bridge NSArray *)val copy];
    }
    CFRelease(val);
    return out;
}

static bool press_music_window_menu_item(AXUIElementRef app, NSString *exactItemTitle) {
    if (!app || !exactItemTitle) return false;
    CFTypeRef mbRef = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXMenuBarAttribute, &mbRef) != kAXErrorSuccess || !mbRef) {
        return false;
    }
    AXUIElementRef mb = (AXUIElementRef)mbRef;
    bool pressed = false;
    for (id topObj in copy_ax_array_attr(mb, kAXChildrenAttribute)) {
        AXUIElementRef top = (__bridge AXUIElementRef)topObj;
        NSString *topTitle = copy_ax_string_attr(top, kAXTitleAttribute);
        if (![topTitle isEqualToString:@"Window"]) continue;

        for (id menuObj in copy_ax_array_attr(top, kAXChildrenAttribute)) {
            AXUIElementRef menu = (__bridge AXUIElementRef)menuObj;
            for (id itemObj in copy_ax_array_attr(menu, kAXChildrenAttribute)) {
                AXUIElementRef item = (__bridge AXUIElementRef)itemObj;
                NSString *title = copy_ax_string_attr(item, kAXTitleAttribute);
                if ([title isEqualToString:exactItemTitle]) {
                    pressed = (AXUIElementPerformAction(item, kAXPressAction) == kAXErrorSuccess);
                    break;
                }
            }
            if (pressed) break;
        }
        if (pressed) break;
    }
    CFRelease(mbRef);
    return pressed;
}

static void find_music_ax_windows(AXUIElementRef app, AXUIElementRef *miniOut, AXUIElementRef *mainOut) {
    if (miniOut) *miniOut = NULL;
    if (mainOut) *mainOut = NULL;
    for (id wObj in copy_ax_array_attr(app, kAXWindowsAttribute)) {
        AXUIElementRef w = (__bridge AXUIElementRef)wObj;
        NSString *title = copy_ax_string_attr(w, kAXTitleAttribute) ?: @"";
        NSString *ident = copy_ax_string_attr(w, kAXIdentifierAttribute) ?: @"";
        bool isMini = ([title caseInsensitiveCompare:@"Mini Player"] == NSOrderedSame) ||
                      [ident containsString:@"MiniPlayer"];
        if (isMini) {
            if (miniOut && !*miniOut) *miniOut = (AXUIElementRef)CFRetain(w);
        } else {
            if (mainOut && !*mainOut) *mainOut = (AXUIElementRef)CFRetain(w);
        }
    }
}

static void set_ax_window_bounds(AXUIElementRef win, double x, double y, double w, double h) {
    if (!win) return;
    AXUIElementSetAttributeValue(win, kAXMinimizedAttribute, kCFBooleanFalse);

    CGPoint pt = CGPointMake(x, y);
    CGSize sz = CGSizeMake(w, h);
    AXValueRef posVal = AXValueCreate(kAXValueTypeCGPoint, &pt);
    AXValueRef sizeVal = AXValueCreate(kAXValueTypeCGSize, &sz);

    if (posVal) {
        AXUIElementSetAttributeValue(win, kAXPositionAttribute, posVal);
    }
    if (sizeVal) {
        AXUIElementSetAttributeValue(win, kAXSizeAttribute, sizeVal);
        CFRelease(sizeVal);
    }
    if (posVal) {
        AXUIElementSetAttributeValue(win, kAXPositionAttribute, posVal);
        CFRelease(posVal);
    }
}

static bool read_ax_window_bounds(AXUIElementRef win, CGRect *outRect) {
    if (!win || !outRect) return false;
    CFTypeRef posRef = NULL;
    CFTypeRef sizeRef = NULL;
    if (AXUIElementCopyAttributeValue(win, kAXPositionAttribute, &posRef) != kAXErrorSuccess || !posRef) {
        return false;
    }
    if (AXUIElementCopyAttributeValue(win, kAXSizeAttribute, &sizeRef) != kAXErrorSuccess || !sizeRef) {
        CFRelease(posRef);
        return false;
    }
    CGPoint pt = CGPointZero;
    CGSize sz = CGSizeZero;
    bool ok = AXValueGetValue((AXValueRef)posRef, kAXValueTypeCGPoint, &pt) &&
              AXValueGetValue((AXValueRef)sizeRef, kAXValueTypeCGSize, &sz);
    CFRelease(posRef);
    CFRelease(sizeRef);
    if (ok) {
        *outRect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
    }
    return ok;
}

static void spotapple_tuck_main_music_window_if_misplaced(void) {
    if (!g_has_last_layout || !AXIsProcessTrusted() || spotapple_is_music_frontmost()) {
        return;
    }
    int32_t pid = spotapple_music_pid();
    if (pid <= 0) return;
    AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
    if (!app) return;
    AXUIElementSetMessagingTimeout(app, 0.35f);

    AXUIElementRef miniWin = NULL;
    AXUIElementRef mainWin = NULL;
    find_music_ax_windows(app, &miniWin, &mainWin);
    if (mainWin) {
        CGRect cur = CGRectZero;
        if (read_ax_window_bounds(mainWin, &cur)) {
            bool offscreenOrOverlapping =
                cur.origin.x < (double)g_last_layout.spotify_x ||
                cur.origin.y > (double)g_last_layout.spotify_y + 120.0 ||
                (cur.origin.x + cur.size.width) > (double)g_last_layout.mini_x - 2.0 ||
                cur.size.width < 600.0 ||
                cur.size.height < 400.0;
            if (offscreenOrOverlapping) {
                double insetW = fmax(760.0, (double)g_last_layout.spotify_w - 40.0);
                double insetH = fmax(560.0, (double)g_last_layout.spotify_h - 40.0);
                set_ax_window_bounds(
                    mainWin,
                    (double)g_last_layout.spotify_x + 20.0,
                    (double)g_last_layout.spotify_y + 20.0,
                    insetW,
                    insetH
                );
            }
        }
    }
    if (miniWin) CFRelease(miniWin);
    if (mainWin) CFRelease(mainWin);
    CFRelease(app);
}

bool spotapple_arrange_music_windows(const SpotAppleLayout *layout, bool open_mini_player, bool bring_to_front) {
    if (!layout || !AXIsProcessTrusted()) return false;
    g_last_layout = *layout;
    g_has_last_layout = true;
    @autoreleasepool {
        int32_t pid = spotapple_music_pid();
        if (pid <= 0) return false;

        void *guard = bring_to_front ? NULL : spotapple_focus_guard_begin();
        spotapple_ensure_music_unhidden();

        AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
        if (!app) {
            if (guard) spotapple_focus_guard_end(guard);
            return false;
        }
        AXUIElementSetMessagingTimeout(app, 0.45f);

        AXUIElementRef miniWin = NULL;
        AXUIElementRef mainWin = NULL;
        find_music_ax_windows(app, &miniWin, &mainWin);

        if (!miniWin && open_mini_player) {
            if (press_music_window_menu_item(app, @"Mini Player")) {
                for (int i = 0; i < 25 && !miniWin; i++) {
                    usleep(20000);
                    if (mainWin) {
                        CFRelease(mainWin);
                        mainWin = NULL;
                    }
                    find_music_ax_windows(app, &miniWin, &mainWin);
                }
            }
        }

        if (miniWin && !mainWin) {
            if (press_music_window_menu_item(app, @"Music")) {
                for (int i = 0; i < 20 && !mainWin; i++) {
                    usleep(20000);
                    if (miniWin) {
                        CFRelease(miniWin);
                        miniWin = NULL;
                    }
                    find_music_ax_windows(app, &miniWin, &mainWin);
                }
            }
        }

        if (mainWin) {
            // Keep main Music window tucked cleanly inside the left pane behind Spotify.
            double insetW = fmax(760.0, (double)layout->spotify_w - 40.0);
            double insetH = fmax(560.0, (double)layout->spotify_h - 40.0);
            set_ax_window_bounds(
                mainWin,
                (double)layout->spotify_x + 20.0,
                (double)layout->spotify_y + 20.0,
                insetW,
                insetH
            );
        }

        bool ok = false;
        if (miniWin) {
            set_ax_window_bounds(
                miniWin,
                (double)layout->mini_x,
                (double)layout->mini_y,
                (double)layout->mini_w,
                (double)layout->mini_h
            );
            if (bring_to_front) {
                NSRunningApplication *musicApp =
                    [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
                reactivate_app(musicApp);
                AXUIElementPerformAction(miniWin, kAXRaiseAction);
                usleep(40000);
            }
            ok = true;
        }

        if (miniWin) CFRelease(miniWin);
        if (mainWin) CFRelease(mainWin);
        CFRelease(app);
        if (guard) spotapple_focus_guard_end(guard);
        return ok;
    }
}


void spotapple_free_cstr(char *p) {
    if (p) free(p);
}
