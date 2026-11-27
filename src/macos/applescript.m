#import <Cocoa/Cocoa.h>
#import <dispatch/dispatch.h>
#include <stdlib.h>
#include <string.h>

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
                        @"with timeout of 2 seconds\n"
                        @"    tell application \"Music\" to if player state is playing then pause\n"
                        @"end timeout");
                    break;
                case 2:
                    script = compile_cached(&g_script_resume,
                        @"with timeout of 2 seconds\n"
                        @"    tell application \"Music\" to if player state is not playing then play\n"
                        @"end timeout");
                    break;
                case 3:
                    script = compile_cached(&g_script_next_play,
                        @"with timeout of 2 seconds\n"
                        @"    tell application \"Music\"\n"
                        @"        next track\n"
                        @"        if player state is not playing then play\n"
                        @"    end tell\n"
                        @"end timeout");
                    break;
                case 4:
                    script = compile_cached(&g_script_status,
                        @"with timeout of 2 seconds\n"
                        @"    tell application \"Music\"\n"
                        @"        set playerState to (player state as text)\n"
                        @"        if playerState is \"stopped\" then\n"
                        @"            return \"stopped\" & tab & \"\" & tab & \"0\"\n"
                        @"        end if\n"
                        @"        set trackName to \"\"\n"
                        @"        try\n"
                        @"            set trackName to (name of current track as text)\n"
                        @"        end try\n"
                        @"        set playerPos to 0\n"
                        @"        try\n"
                        @"            set playerPos to player position\n"
                        @"        end try\n"
                        @"        return playerState & tab & trackName & tab & (playerPos as text)\n"
                        @"    end tell\n"
                        @"end timeout");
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

bool spotapple_is_music_hidden(void) {
    @autoreleasepool {
        NSArray<NSRunningApplication *> *apps =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.Music"];
        NSRunningApplication *first = [apps firstObject];
        return first ? (bool)first.isHidden : false;
    }
}

int32_t spotapple_frontmost_pid(void) {
    @autoreleasepool {
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        return front ? (int32_t)front.processIdentifier : -1;
    }
}

char *spotapple_frontmost_bundle_id(void) {
    @autoreleasepool {
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        NSString *bid = front.bundleIdentifier ?: @"";
        return strdup([bid UTF8String]);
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

void spotapple_free_cstr(char *p) {
    if (p) free(p);
}
