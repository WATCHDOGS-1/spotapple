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

void spotapple_free_cstr(char *p) {
    if (p) free(p);
}
