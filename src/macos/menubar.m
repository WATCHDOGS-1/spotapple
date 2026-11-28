#import <Cocoa/Cocoa.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Security/Security.h>

typedef void (*SpotAppleActionCallback)(int32_t action);

static SpotAppleActionCallback g_action_cb = NULL;
static NSStatusItem *g_status_item = nil;
static NSMenuItem *g_status_line = nil;
static NSMenuItem *g_ax_item = nil;
static NSMenuItem *g_toggle_item = nil;
static NSTimer *g_ax_timer = nil;
static NSPanel *g_ax_panel = nil;
static BOOL g_last_trusted = NO;

static void refresh_ax_menu_item(void) {
    bool trusted = AXIsProcessTrusted();
    if (g_ax_item) {
        if (trusted) {
            [g_ax_item setTitle:@"✓ Accessibility Enabled"];
            [g_ax_item setEnabled:NO];
        } else {
            [g_ax_item setTitle:@"⚠ Enable Accessibility (Click to Fix)..."];
            [g_ax_item setEnabled:YES];
        }
    }
    if (trusted && !g_last_trusted) {
        g_last_trusted = YES;
        if (g_ax_panel) {
            [g_ax_panel orderOut:nil];
        }
        if (g_action_cb) {
            g_action_cb(6);
        }
    } else if (!trusted) {
        g_last_trusted = NO;
    }
}

bool spotapple_is_adhoc_signed(void) {
    @autoreleasepool {
        SecCodeRef selfCode = NULL;
        if (SecCodeCopySelf(kSecCSDefaultFlags, &selfCode) != errSecSuccess || !selfCode) {
            return true;
        }
        SecRequirementRef req = NULL;
        OSStatus st = SecCodeCopyDesignatedRequirement(selfCode, kSecCSDefaultFlags, &req);
        CFRelease(selfCode);
        if (st != errSecSuccess || !req) {
            return true;
        }
        CFStringRef reqStr = NULL;
        st = SecRequirementCopyString(req, kSecCSDefaultFlags, &reqStr);
        CFRelease(req);
        if (st != errSecSuccess || !reqStr) {
            return true;
        }
        NSString *s = CFBridgingRelease(reqStr);
        return [s containsString:@"cdhash"];
    }
}

static volatile bool g_app_ready = false;

@interface SpotAppleMenuDelegate : NSObject <NSApplicationDelegate>
- (void)onToggle:(id)sender;
- (void)onOpenSpotify:(id)sender;
- (void)onOpenMusic:(id)sender;
- (void)onArrangeWindows:(id)sender;
- (void)onRefreshLibrary:(id)sender;
- (void)onGrantAccessibility:(id)sender;
- (void)onDismissAxPanel:(id)sender;
- (void)onAxPoll:(NSTimer *)timer;
- (void)onQuit:(id)sender;
@end

@implementation SpotAppleMenuDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    g_app_ready = true;

    g_status_item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    NSStatusBarButton *btn = g_status_item.button;
    if (btn) {
        NSImage *img = [NSImage imageWithSystemSymbolName:@"music.note.list"
                                accessibilityDescription:@"SpotApple"];
        if (img) {
            [img setTemplate:YES];
            btn.image = img;
        } else {
            btn.title = @"♫ SpotApple";
        }
        btn.toolTip = @"SpotApple v1.0.0: Spotify Frontend + Apple Music Lossless Player";
    }

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"SpotApple"];
    g_status_line = [[NSMenuItem alloc] initWithTitle:@"Starting Spotify & Apple Music..."
                                              action:nil
                                       keyEquivalent:@""];
    [g_status_line setEnabled:NO];
    [menu addItem:g_status_line];

    g_ax_item = [[NSMenuItem alloc] initWithTitle:@"Accessibility Status"
                                           action:@selector(onGrantAccessibility:)
                                    keyEquivalent:@""];
    [g_ax_item setTarget:self];
    g_last_trusted = AXIsProcessTrusted();
    refresh_ax_menu_item();
    [menu addItem:g_ax_item];
    [menu addItem:[NSMenuItem separatorItem]];

    g_toggle_item = [[NSMenuItem alloc] initWithTitle:@"Pause Sync"
                                              action:@selector(onToggle:)
                                       keyEquivalent:@""];
    [g_toggle_item setTarget:self];
    [menu addItem:g_toggle_item];

    NSMenuItem *openSp = [[NSMenuItem alloc] initWithTitle:@"Show Spotify Window"
                                                    action:@selector(onOpenSpotify:)
                                             keyEquivalent:@""];
    [openSp setTarget:self];
    [menu addItem:openSp];

    NSMenuItem *openAm = [[NSMenuItem alloc] initWithTitle:@"Open Apple Music"
                                                    action:@selector(onOpenMusic:)
                                             keyEquivalent:@""];
    [openAm setTarget:self];
    [menu addItem:openAm];

    NSMenuItem *arrangeItem = [[NSMenuItem alloc] initWithTitle:@"Arrange Spotify + Apple Music"
                                                         action:@selector(onArrangeWindows:)
                                                  keyEquivalent:@""];
    [arrangeItem setTarget:self];
    [menu addItem:arrangeItem];

    NSMenuItem *refreshLib = [[NSMenuItem alloc] initWithTitle:@"Refresh Apple Music Library"
                                                        action:@selector(onRefreshLibrary:)
                                                 keyEquivalent:@""];
    [refreshLib setTarget:self];
    [menu addItem:refreshLib];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit SpotApple"
                                                      action:@selector(onQuit:)
                                               keyEquivalent:@"q"];
    [quitItem setTarget:self];
    [menu addItem:quitItem];

    g_status_item.menu = menu;

    g_ax_timer = [NSTimer scheduledTimerWithTimeInterval:1.2
                                                  target:self
                                                selector:@selector(onAxPoll:)
                                                userInfo:nil
                                                 repeats:YES];
}

- (void)onAxPoll:(NSTimer *)timer {
    refresh_ax_menu_item();
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    if (g_action_cb) g_action_cb(2);
    return YES;
}

- (void)onToggle:(id)sender {
    if (g_action_cb) g_action_cb(1);
}

- (void)onOpenSpotify:(id)sender {
    if (g_action_cb) g_action_cb(2);
}

- (void)onOpenMusic:(id)sender {
    if (g_action_cb) g_action_cb(3);
}

- (void)onArrangeWindows:(id)sender {
    if (g_action_cb) g_action_cb(8);
}

- (void)onRefreshLibrary:(id)sender {
    if (g_action_cb) g_action_cb(7);
}

- (void)onGrantAccessibility:(id)sender {
    if (g_action_cb) g_action_cb(5);
}

- (void)onDismissAxPanel:(id)sender {
    if (g_ax_panel) {
        [g_ax_panel orderOut:nil];
    }
}

- (void)onQuit:(id)sender {
    if (g_action_cb) g_action_cb(4);
}
@end

static SpotAppleMenuDelegate *g_delegate = nil;

bool spotapple_menubar_is_ready(void) {
    return g_app_ready;
}

void spotapple_run_app(SpotAppleActionCallback cb) {
    @autoreleasepool {
        g_action_cb = cb;
        [NSApplication sharedApplication];
        g_delegate = [[SpotAppleMenuDelegate alloc] init];
        [NSApp setDelegate:g_delegate];
        [NSApp run];
    }
}

void spotapple_set_status(const char *status_utf8, bool sync_enabled) {
    if (!status_utf8) return;
    NSString *text = [NSString stringWithUTF8String:status_utf8];
    if (!text) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_status_line) {
            [g_status_line setTitle:text];
        }
        if (g_toggle_item) {
            [g_toggle_item setTitle:(sync_enabled ? @"Pause Sync" : @"Resume Sync")];
        }
        refresh_ax_menu_item();
    });
}

bool spotapple_prompt_accessibility(void) {
    @autoreleasepool {
        NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt: @YES};
        bool trusted = AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);
        dispatch_async(dispatch_get_main_queue(), ^{
            refresh_ax_menu_item();
        });
        return trusted;
    }
}

void spotapple_open_accessibility_settings(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSURL *url = [NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"];
        if (url) {
            [[NSWorkspace sharedWorkspace] openURL:url];
        }
    });
}

void spotapple_show_accessibility_guide(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (AXIsProcessTrusted()) {
            refresh_ax_menu_item();
            return;
        }
        if (!g_ax_panel) {
            bool isAdhoc = spotapple_is_adhoc_signed();
            NSRect rect = NSMakeRect(0, 0, 480, 192);
            g_ax_panel = [[NSPanel alloc] initWithContentRect:rect
                                                    styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable)
                                                      backing:NSBackingStoreBuffered
                                                        defer:NO];
            [g_ax_panel setTitle:(isAdhoc ? @"SpotApple — Enable Accessibility (Ad-Hoc Build)"
                                          : @"SpotApple — Enable Accessibility Once")];
            [g_ax_panel setLevel:NSFloatingWindowLevel];
            [g_ax_panel center];

            NSView *content = g_ax_panel.contentView;
            NSTextField *msg = [[NSTextField alloc] initWithFrame:NSMakeRect(20, 62, 440, 110)];
            [msg setEditable:NO];
            [msg setBezeled:NO];
            [msg setDrawsBackground:NO];
            if (isAdhoc) {
                [msg setStringValue:
                    @"This build is ad-hoc signed (CDHash-pinned), so macOS resets Accessibility after rebuilds. Tip: build via ./scripts/build_app.sh for persistent local signing.\n"
                    @"1. Click Open Accessibility Settings below.\n"
                    @"2. Select any older SpotApple entry and click (−), then click (+) to add /Applications/SpotApple.app."];
            } else {
                [msg setStringValue:
                    @"SpotApple uses Accessibility once to play/stage brand-new non-library Apple Music songs (library & staged tracks play directly).\n"
                    @"1. Click Open Accessibility Settings below and enable SpotApple.\n"
                    @"2. Upgrading from an older ad-hoc build? Remove the old entry (−) and (+) add /Applications/SpotApple.app once — future rebuilds keep this permission automatically."];
            }
            [content addSubview:msg];

            NSButton *openBtn = [[NSButton alloc] initWithFrame:NSMakeRect(260, 18, 200, 32)];
            [openBtn setTitle:@"Open Accessibility Settings"];
            [openBtn setBezelStyle:NSBezelStyleRounded];
            [openBtn setKeyEquivalent:@"\r"];
            [openBtn setTarget:g_delegate];
            [openBtn setAction:@selector(onGrantAccessibility:)];
            [content addSubview:openBtn];

            NSButton *laterBtn = [[NSButton alloc] initWithFrame:NSMakeRect(20, 18, 96, 32)];
            [laterBtn setTitle:@"Dismiss"];
            [laterBtn setBezelStyle:NSBezelStyleRounded];
            [laterBtn setTarget:g_delegate];
            [laterBtn setAction:@selector(onDismissAxPanel:)];
            [content addSubview:laterBtn];
        }
        [g_ax_panel makeKeyAndOrderFront:nil];
        [NSApp activateIgnoringOtherApps:YES];
    });
}

void spotapple_terminate(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp terminate:nil];
    });
}

void spotapple_activate_pid(int32_t pid) {
    if (pid <= 0) return;
    dispatch_async(dispatch_get_main_queue(), ^{
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
        if (app) {
            if (@available(macOS 14.0, *)) {
                [app activateWithOptions:0];
            } else {
                #pragma clang diagnostic push
                #pragma clang diagnostic ignored "-Wdeprecated-declarations"
                [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
                #pragma clang diagnostic pop
            }
        }
    });
}
