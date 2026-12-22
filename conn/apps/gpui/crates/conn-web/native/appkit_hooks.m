// AppKit glue for running CEF inside a GPUI or AppKit host on macOS.
// Adapted from Threadbear's `desktop/web/native/appkit_hooks.m` (which adapts
// Ghostex's `GpuiCefAppKitHooks.m`, MIT licensed).
#import <AppKit/AppKit.h>
#import <CoreFoundation/CoreFoundation.h>
#import <objc/runtime.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// CEF's message pump traps unless NSApp conforms to CefAppProtocol.
// GPUI owns the NSApplication subclass, so we attach the protocol and
// `isHandlingSendEvent` state at runtime.
@protocol CrAppProtocol
- (BOOL)isHandlingSendEvent;
@end
@protocol CrAppControlProtocol <CrAppProtocol>
- (void)setHandlingSendEvent:(BOOL)handlingSendEvent;
@end
@protocol CefAppProtocol <CrAppControlProtocol>
@end

static BOOL g_handlingSendEvent = NO;

@interface NSApplication (ConnCEF) <CefAppProtocol>
- (BOOL)isHandlingSendEvent;
- (void)setHandlingSendEvent:(BOOL)handlingSendEvent;
- (void)connCefSendEvent:(NSEvent *)event;
@end

@implementation NSApplication (ConnCEF)
- (BOOL)isHandlingSendEvent {
  return g_handlingSendEvent;
}
- (void)setHandlingSendEvent:(BOOL)handlingSendEvent {
  g_handlingSendEvent = handlingSendEvent;
}
- (void)connCefSendEvent:(NSEvent *)event {
  BOOL was = g_handlingSendEvent;
  g_handlingSendEvent = YES;
  // Swizzled: calls the original -sendEvent:.
  [self connCefSendEvent:event];
  g_handlingSendEvent = was;
}
@end

void conn_cef_install_app_hooks(void) {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    Class baseClass = [NSApplication class];
    Method original = class_getInstanceMethod(baseClass, @selector(sendEvent:));
    Method swapped = class_getInstanceMethod(baseClass, @selector(connCefSendEvent:));
    if (original && swapped) {
      method_exchangeImplementations(original, swapped);
    }
    class_addProtocol(baseClass, @protocol(CrAppProtocol));
    class_addProtocol(baseClass, @protocol(CrAppControlProtocol));
    class_addProtocol(baseClass, @protocol(CefAppProtocol));
  });
  if (NSApp) {
    Class appClass = object_getClass(NSApp);
    class_addProtocol(appClass, @protocol(CrAppProtocol));
    class_addProtocol(appClass, @protocol(CrAppControlProtocol));
    class_addProtocol(appClass, @protocol(CefAppProtocol));
  }
}

// Implemented in Rust (`mac/host.rs`): initializes CEF and runs Chromium's
// message loop on the main thread.
extern void conn_cef_run_message_loop(void);

static BOOL g_startPending = NO;
static BOOL g_loopRunning = NO;

static void conn_cef_schedule_start(CFTimeInterval delay) {
  CFRunLoopTimerRef timer = CFRunLoopTimerCreateWithHandler(
      kCFAllocatorDefault, CFAbsoluteTimeGetCurrent() + delay, 0, 0, 0,
      ^(CFRunLoopTimerRef firedTimer) {
        (void)firedTimer;
        if (!g_startPending) {
          return;
        }
        if (NSApp.modalWindow != nil) {
          conn_cef_schedule_start(0.25);
          return;
        }
        g_startPending = NO;
        g_loopRunning = YES;
        conn_cef_run_message_loop();
        g_loopRunning = NO;
      });
  CFRunLoopAddTimer(CFRunLoopGetMain(), timer, kCFRunLoopDefaultMode);
  CFRelease(timer);
}

// Uses a CFRunLoopTimer (never dispatch_async on the main queue) so that
// entering `cef_run_message_loop()` does not starve GPUI's main-queue tasks.
void conn_cef_start_message_loop(void) {
  if (g_startPending || g_loopRunning) {
    return;
  }
  g_startPending = YES;
  conn_cef_schedule_start(0);
  CFRunLoopWakeUp(CFRunLoopGetMain());
}

// The standalone host has no [NSApp run] to service native callbacks as views close.
void conn_cef_run_loop_slice(double seconds) {
  @autoreleasepool {
    CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, false);
  }
}

const char *conn_main_bundle_identifier(void) {
  NSString *identifier = [[NSBundle mainBundle] bundleIdentifier];
  return identifier ? identifier.UTF8String : NULL;
}

// ---------------------------------------------------------------------------
// Context-menu actions: the general pasteboard and the default URL handler.
// ---------------------------------------------------------------------------

bool conn_web_pasteboard_set_string(const char *utf8) {
  if (!utf8) {
    return false;
  }
  @autoreleasepool {
    NSString *text = [NSString stringWithUTF8String:utf8];
    if (!text) {
      return false;
    }
    NSPasteboard *board = [NSPasteboard generalPasteboard];
    [board clearContents];
    return [board setString:text forType:NSPasteboardTypeString];
  }
}

bool conn_web_pasteboard_set_png(const uint8_t *bytes, size_t length) {
  if (!bytes || length == 0) {
    return false;
  }
  @autoreleasepool {
    NSData *data = [NSData dataWithBytes:bytes length:length];
    NSPasteboard *board = [NSPasteboard generalPasteboard];
    [board clearContents];
    return [board setData:data forType:NSPasteboardTypePNG];
  }
}

bool conn_web_open_url(const char *utf8) {
  if (!utf8) {
    return false;
  }
  @autoreleasepool {
    NSString *text = [NSString stringWithUTF8String:utf8];
    NSURL *url = text ? [NSURL URLWithString:text] : nil;
    return url ? [[NSWorkspace sharedWorkspace] openURL:url] : false;
  }
}

// ---------------------------------------------------------------------------
// Minimal AppKit run-loop helpers for standalone examples (e.g. `cef_smoke`).
// ---------------------------------------------------------------------------

void conn_smoke_init_app(void) {
  @autoreleasepool {
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
  }
}

void conn_smoke_schedule_timer(double intervalSeconds, void (*callback)(void *), void *ctx) {
  if (!callback || intervalSeconds <= 0.0) {
    return;
  }
  CFRunLoopTimerRef timer = CFRunLoopTimerCreateWithHandler(
      kCFAllocatorDefault, CFAbsoluteTimeGetCurrent() + intervalSeconds, intervalSeconds, 0, 0,
      ^(CFRunLoopTimerRef firedTimer) {
        (void)firedTimer;
        callback(ctx);
      });
  CFRunLoopAddTimer(CFRunLoopGetMain(), timer, kCFRunLoopCommonModes);
  CFRelease(timer);
}

void conn_smoke_run_app(void) {
  @autoreleasepool {
    [NSApp run];
  }
}

// ---------------------------------------------------------------------------
// Native window observer: the persistent CEF host shows no AppKit window, ever.
//
// Installed once for the life of the process, it counts every NSWindow (and so
// every NSPanel, NSAlert window, Save/Open panel and sheet) that is created or
// put on screen, however briefly, by hooking the designated initializers and
// the ordering, modal and sheet entry points, with notifications as a
// backstop. Pointers stay `void *` so ARC never retains or releases through a
// hook (initializers consume `self`).
// ---------------------------------------------------------------------------

#include <stdatomic.h>
#include <stdio.h>

static _Atomic uint64_t g_windowsCreated = 0;
static _Atomic uint64_t g_windowsOrdered = 0;
static _Atomic uint64_t g_windowsModal = 0;
static _Atomic uint64_t g_windowsSheets = 0;
static _Atomic uint64_t g_windowsNotified = 0;

static void conn_web_note_window(_Atomic uint64_t *counter, const char *what, void *object) {
  atomic_fetch_add(counter, 1);
  const char *name = object ? class_getName(object_getClass((__bridge id)object)) : "?";
  fprintf(stderr, "conn-web: native window observed: %s (%s)\n", what, name);
}

// Replaces `sel` on `cls` (adding an override when `cls` only inherits it) and
// returns the implementation to forward to, or NULL when `cls` lacks `sel`.
static IMP conn_web_hook(Class cls, SEL sel, id block) {
  Method method = class_getInstanceMethod(cls, sel);
  if (!method) {
    return NULL;
  }
  IMP replacement = imp_implementationWithBlock(block);
  IMP original = method_getImplementation(method);
  if (!class_addMethod(cls, sel, replacement, method_getTypeEncoding(method))) {
    original = method_setImplementation(method, replacement);
  }
  return original;
}

typedef void *(*InitRectFn)(void *, SEL, NSRect, NSWindowStyleMask, NSBackingStoreType, BOOL);
typedef void *(*InitRectScreenFn)(void *, SEL, NSRect, NSWindowStyleMask, NSBackingStoreType,
                                  BOOL, void *);
typedef void (*OrderFn)(void *, SEL, NSWindowOrderingMode, NSInteger);
typedef void (*ObjectFn)(void *, SEL, void *);
typedef void (*PlainFn)(void *, SEL);
typedef NSModalResponse (*ModalWindowFn)(void *, SEL, void *);
typedef void *(*SessionFn)(void *, SEL, void *);
typedef NSModalResponse (*RunModalFn)(void *, SEL);
typedef void (*SheetFn)(void *, SEL, void *, void *);

static InitRectFn g_initRect;
static InitRectScreenFn g_initRectScreen;
static OrderFn g_orderWindow;
static ObjectFn g_makeKeyAndOrderFront;
static PlainFn g_orderFrontRegardless;
static SheetFn g_beginSheet;
static SheetFn g_beginCriticalSheet;
static ModalWindowFn g_runModalForWindow;
static SessionFn g_beginModalSession;
static RunModalFn g_alertRunModal;
static SheetFn g_alertBeginSheet;
static RunModalFn g_savePanelRunModal;
static SheetFn g_savePanelBeginSheet;
static ObjectFn g_savePanelBegin;

bool conn_web_install_window_observer(void) {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    Class window = [NSWindow class];
    SEL initRect = @selector(initWithContentRect:styleMask:backing:defer:);
    g_initRect = (InitRectFn)conn_web_hook(
        window, initRect,
        ^void *(void *self, NSRect rect, NSWindowStyleMask style, NSBackingStoreType backing,
                BOOL defer) {
          conn_web_note_window(&g_windowsCreated, "created", self);
          return g_initRect(self, initRect, rect, style, backing, defer);
        });
    SEL initRectScreen = @selector(initWithContentRect:styleMask:backing:defer:screen:);
    g_initRectScreen = (InitRectScreenFn)conn_web_hook(
        window, initRectScreen,
        ^void *(void *self, NSRect rect, NSWindowStyleMask style, NSBackingStoreType backing,
                BOOL defer, void *screen) {
          conn_web_note_window(&g_windowsCreated, "created", self);
          return g_initRectScreen(self, initRectScreen, rect, style, backing, defer, screen);
        });
    SEL orderWindow = @selector(orderWindow:relativeTo:);
    g_orderWindow = (OrderFn)conn_web_hook(
        window, orderWindow, ^(void *self, NSWindowOrderingMode place, NSInteger other) {
          if (place != NSWindowOut) {
            conn_web_note_window(&g_windowsOrdered, "ordered", self);
          }
          g_orderWindow(self, orderWindow, place, other);
        });
    SEL makeKey = @selector(makeKeyAndOrderFront:);
    g_makeKeyAndOrderFront = (ObjectFn)conn_web_hook(window, makeKey, ^(void *self, void *sender) {
      conn_web_note_window(&g_windowsOrdered, "made key and ordered front", self);
      g_makeKeyAndOrderFront(self, makeKey, sender);
    });
    SEL regardless = @selector(orderFrontRegardless);
    g_orderFrontRegardless = (PlainFn)conn_web_hook(window, regardless, ^(void *self) {
      conn_web_note_window(&g_windowsOrdered, "ordered front regardless", self);
      g_orderFrontRegardless(self, regardless);
    });
    SEL beginSheet = @selector(beginSheet:completionHandler:);
    g_beginSheet = (SheetFn)conn_web_hook(window, beginSheet, ^(void *self, void *sheet, void *done) {
      conn_web_note_window(&g_windowsSheets, "sheet", sheet);
      g_beginSheet(self, beginSheet, sheet, done);
    });
    SEL beginCritical = @selector(beginCriticalSheet:completionHandler:);
    g_beginCriticalSheet =
        (SheetFn)conn_web_hook(window, beginCritical, ^(void *self, void *sheet, void *done) {
          conn_web_note_window(&g_windowsSheets, "critical sheet", sheet);
          g_beginCriticalSheet(self, beginCritical, sheet, done);
        });

    Class app = [NSApplication class];
    SEL runModal = @selector(runModalForWindow:);
    g_runModalForWindow =
        (ModalWindowFn)conn_web_hook(app, runModal, ^NSModalResponse(void *self, void *modal) {
          conn_web_note_window(&g_windowsModal, "modal", modal);
          return g_runModalForWindow(self, runModal, modal);
        });
    SEL session = @selector(beginModalSessionForWindow:);
    g_beginModalSession = (SessionFn)conn_web_hook(app, session, ^void *(void *self, void *modal) {
      conn_web_note_window(&g_windowsModal, "modal session", modal);
      return g_beginModalSession(self, session, modal);
    });

    Class alert = [NSAlert class];
    SEL alertRun = @selector(runModal);
    g_alertRunModal = (RunModalFn)conn_web_hook(alert, alertRun, ^NSModalResponse(void *self) {
      conn_web_note_window(&g_windowsModal, "alert", self);
      return g_alertRunModal(self, alertRun);
    });
    SEL alertSheet = @selector(beginSheetModalForWindow:completionHandler:);
    g_alertBeginSheet =
        (SheetFn)conn_web_hook(alert, alertSheet, ^(void *self, void *parent, void *done) {
          conn_web_note_window(&g_windowsSheets, "alert sheet", self);
          g_alertBeginSheet(self, alertSheet, parent, done);
        });

    Class savePanel = [NSSavePanel class];
    SEL panelRun = @selector(runModal);
    g_savePanelRunModal =
        (RunModalFn)conn_web_hook(savePanel, panelRun, ^NSModalResponse(void *self) {
          conn_web_note_window(&g_windowsModal, "save/open panel", self);
          return g_savePanelRunModal(self, panelRun);
        });
    SEL panelSheet = @selector(beginSheetModalForWindow:completionHandler:);
    g_savePanelBeginSheet =
        (SheetFn)conn_web_hook(savePanel, panelSheet, ^(void *self, void *parent, void *done) {
          conn_web_note_window(&g_windowsSheets, "save/open panel sheet", self);
          g_savePanelBeginSheet(self, panelSheet, parent, done);
        });
    SEL panelBegin = @selector(beginWithCompletionHandler:);
    g_savePanelBegin = (ObjectFn)conn_web_hook(savePanel, panelBegin, ^(void *self, void *done) {
      conn_web_note_window(&g_windowsModal, "save/open panel", self);
      g_savePanelBegin(self, panelBegin, done);
    });

    NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
    for (NSNotificationName name in @[
           NSWindowDidBecomeKeyNotification, NSWindowDidBecomeMainNotification,
           NSWindowWillBeginSheetNotification, NSWindowDidChangeOcclusionStateNotification
         ]) {
      [center addObserverForName:name
                          object:nil
                           queue:nil
                      usingBlock:^(NSNotification *note) {
                        conn_web_note_window(&g_windowsNotified, name.UTF8String,
                                             (__bridge void *)note.object);
                      }];
    }
  });
  return true;
}

// What the observer saw since it was installed: created, ordered, modal,
// sheets, notified.
void conn_web_window_counts(uint64_t out[5]) {
  if (!out) {
    return;
  }
  out[0] = atomic_load(&g_windowsCreated);
  out[1] = atomic_load(&g_windowsOrdered);
  out[2] = atomic_load(&g_windowsModal);
  out[3] = atomic_load(&g_windowsSheets);
  out[4] = atomic_load(&g_windowsNotified);
}

// The observer's own proof (`tests/native_windows.rs`), main thread only:
// creates a borderless window offscreen, orders it in and out, and closes it.
void conn_web_window_observer_probe(void) {
  @autoreleasepool {
    [NSApplication sharedApplication];
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(-10000, -10000, 8, 8)
                                                   styleMask:NSWindowStyleMaskBorderless
                                                     backing:NSBackingStoreBuffered
                                                       defer:YES];
    window.releasedWhenClosed = NO;
    [window orderFront:nil];
    [window orderOut:nil];
    [window close];
  }
}
