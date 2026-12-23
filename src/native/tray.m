// Menu bar status item and AppKit run loop.
//
// NSStatusItem displays plain text natively, so the countdown is just a title
// string beside a template glyph: the logo, or a microphone while recording a
// call, bell.slash while its alerts are off, exclamationmark.triangle while calendar
// fetches fail. The menu is rebuilt each time it opens. Exposed to Rust in
// src/tray.rs.
#import <AppKit/AppKit.h>
#import <stdatomic.h>
#import <stdbool.h>

// This run's log file, set via tray_set_log_path; nil until then. Declared
// before NCMenuActions because its openLog: action reads it.
static NSString *gLogPath = nil;

// The "Alert next call" switch, owned by the tray: Rust arms gDismissTarget each
// tick (next call's start unix time; 0 = no call, item disabled) and a click
// flips gDismissedTs between 0 (alerts on) and the target (off, "dismissed").
// Atomics: Rust polls off-main-thread.
static _Atomic int64_t gDismissTarget = 0;
static _Atomic int64_t gDismissedTs = 0;

// Rust's audio self-test, registered via tray_set_check_audio; NULL until
// then, when the "Check audio" item is disabled. Speech blocks for seconds,
// so checkAudio: runs it on a background queue, never the main thread.
static void (*gCheckAudio)(void) = NULL;

// Created once in tray_run on the main thread; live for the process lifetime.
static NSStatusItem *gStatusItem = nil;
// Rust's side of the menu, registered via tray_set_menu; NULL until then.
// gMenuModel returns JSON that gFreeModel must release; see src/menu.rs.
static char *(*gMenuModel)(void) = NULL;
static void (*gFreeModel)(char *) = NULL;
static void (*gMenuAction)(const char *) = NULL;
// Last raw countdown text from Rust; render() derives the display from it.
static NSString *gTitle = @"...";
// True while calendar fetches are failing (set via tray_set_warning); shown
// as a warning triangle beside the countdown, replacing the idle logo.
static bool gWarning = false;
// True while a permission is missing (set via tray_set_permission_warning);
// shown as a warning triangle beside the logo or whatever symbol replaces it.
static bool gNeedsPermission = false;
// True while a call is being recorded (set via tray_set_recording).
static bool gRecording = false;
// The stopwatch-lens logo (assets/tray-icon.png in Resources), shown instead
// of the idle "..." text; nil outside a bundle, which falls back to "...".
static NSImage *gIdleIcon = nil;

// Two template images side by side as one, for the status item's single image.
static NSImage *beside(NSImage *left, NSImage *right) {
  NSSize a = left.size, b = right.size;
  CGFloat gap = 3;
  NSSize size = NSMakeSize(a.width + gap + b.width, MAX(a.height, b.height));
  NSImage *image = [NSImage imageWithSize:size
                                  flipped:NO
                           drawingHandler:^BOOL(__unused NSRect rect) {
                             [left drawInRect:NSMakeRect(0, (size.height - a.height) / 2, a.width, a.height)];
                             [right drawInRect:NSMakeRect(a.width + gap, (size.height - b.height) / 2, b.width, b.height)];
                             return YES;
                           }];
  image.template = YES;
  return image;
}

// Renders the status item from (gTitle, gDismissedTs, gWarning, gRecording,
// gNeedsPermission) —
// the one place display state is applied, called when any input changes. One
// image slot, so priority: microphone > dismissed bell > warning > logo (a
// hidden warning still shows in the tooltip). A missing permission adds a
// triangle beside that image, unless it is the triangle already. Main thread only.
static void render(void) {
  bool idle = [gTitle isEqualToString:@"..."];
  NSString *symbol = nil, *description = nil;
  if (gRecording) {
    symbol = @"mic.fill";
    description = @"transcribing call";
  } else if (atomic_load(&gDismissedTs) != 0) {
    symbol = @"bell.slash";
    description = @"alerts dismissed";
  } else if (gWarning) {
    symbol = @"exclamationmark.triangle";
    description = @"something is failing, see the log";
  }
  // SF Symbol = monochrome template image, follows menu bar light/dark
  NSImage *image = symbol == nil
                       ? gIdleIcon
                       : [NSImage imageWithSystemSymbolName:symbol
                                   accessibilityDescription:description];
  if (gNeedsPermission && !(symbol != nil && [symbol isEqualToString:@"exclamationmark.triangle"])) {
    NSImage *triangle = [NSImage imageWithSystemSymbolName:@"exclamationmark.triangle"
                                  accessibilityDescription:@"a permission is missing, see the menu"];
    image = image == nil ? triangle : beside(image, triangle);
  }
  // idle shows the image alone; "..." is only for when there is no logo
  gStatusItem.button.title = idle && image != nil ? @"" : gTitle;
  gStatusItem.button.image = image;
  gStatusItem.button.imagePosition =
      image == nil ? NSNoImage : (idle ? NSImageOnly : NSImageLeft);
  gStatusItem.button.toolTip = gWarning            ? @"Something is failing — see the log"
                               : gNeedsPermission ? @"A permission is missing — see the menu"
                                                  : nil;
}

// Target for menu items with custom actions. NSMenuItem holds its target
// weakly, so the static gMenuActions reference below keeps it alive.
@interface NCMenuActions : NSObject <NSMenuDelegate>
@end

static void build_menu(NSMenu *menu);

@implementation NCMenuActions

// Opens the project repository in the default browser.
- (void)openGitHub:(id)sender {
  [[NSWorkspace sharedWorkspace]
      openURL:[NSURL
                  URLWithString:@"https://github.com/samuelcolvin/nextcall"]];
}

// Opens this run's log file in the default .log viewer (same as `open <path>`).
// No-op until Rust has set the path via tray_set_log_path.
- (void)openLog:(id)sender {
  if (gLogPath != nil) {
    [[NSWorkspace sharedWorkspace] openURL:[NSURL fileURLWithPath:gLogPath]];
  }
}

// Speaks a test phrase through the same path alerts use, so the user can
// confirm audio works (right device, not muted) without waiting for a call.
- (void)checkAudio:(id)sender {
  void (*callback)(void) = gCheckAudio;
  if (callback == NULL) {
    return;
  }
  dispatch_async(
      dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_DEFAULT, 0), ^{
        callback();
      });
}

// Turns the armed call's alerts off or back on and re-renders immediately
// (no waiting on the Rust loop, which may be mid-sleep for minutes). Rust
// picks the new state up on its next tick, always before any alert fires.
- (void)dismissCall:(id)sender {
  int64_t target = atomic_load(&gDismissTarget);
  if (target == 0) {
    return;
  }
  atomic_store(&gDismissedTs, atomic_load(&gDismissedTs) == 0 ? target : 0);
  render();
}

// Opens the URL or file a menu item carries: a call's video link, or the last
// transcript.
- (void)openTarget:(NSMenuItem *)sender {
  [[NSWorkspace sharedWorkspace] openURL:sender.representedObject];
}

// Tells Rust about a click on one of its switches, named by the item.
- (void)menuAction:(NSMenuItem *)sender {
  if (gMenuAction != NULL) {
    gMenuAction([sender.representedObject UTF8String]);
  }
}

// Rebuilds the menu just before it opens, so it is never out of date.
- (void)menuNeedsUpdate:(NSMenu *)menu {
  build_menu(menu);
}

// Greys out "Alert next call" when there is no upcoming call (target 0),
// and "Check audio" until Rust has registered its callback.
- (BOOL)validateMenuItem:(NSMenuItem *)item {
  if (item.action == @selector(dismissCall:)) {
    return atomic_load(&gDismissTarget) != 0;
  }
  if (item.action == @selector(checkAudio:)) {
    return gCheckAudio != NULL;
  }
  return YES;
}

@end

// Created once in tray_run on the main thread; live for the process lifetime.
static NCMenuActions *gMenuActions = nil;
// Adds an item handled by NCMenuActions and returns it.
static NSMenuItem *add_item(NSMenu *menu, NSString *title, SEL action) {
  NSMenuItem *item = [menu addItemWithTitle:title action:action keyEquivalent:@""];
  item.target = gMenuActions;
  return item;
}

// Adds a greyed-out line of text: a section heading or a note.
static void add_label(NSMenu *menu, NSString *title) {
  // no action, so NSMenu disables it by itself
  [menu addItemWithTitle:title action:nil keyEquivalent:@""];
}

// Shows a tick on `item` when `on`, and a cross when not: an empty space
// doesn't say that the item is a switch.
static void set_switch(NSMenuItem *item, bool on) {
  item.state = on ? NSControlStateValueOn : NSControlStateValueOff;
  item.offStateImage = [NSImage imageWithSystemSymbolName:@"xmark" accessibilityDescription:@"off"];
}

// Adds an item Rust handles, named by `action`, and returns it.
static NSMenuItem *add_action(NSMenu *menu, NSString *title, NSString *action) {
  NSMenuItem *item = add_item(menu, title, @selector(menuAction:));
  item.representedObject = action;
  return item;
}

// Adds a call that opens its video link: the title with the time below it, or
// after it before macOS 14.4, which has no subtitles.
static void add_call(NSMenu *menu, NSDictionary *call) {
  NSMenuItem *item = add_item(menu, call[@"title"], @selector(openTarget:));
  if (@available(macOS 14.4, *)) {
    item.subtitle = call[@"time"];
  } else {
    item.title = [NSString stringWithFormat:@"%@  (%@)", call[@"title"], call[@"time"]];
  }
  item.representedObject = [NSURL URLWithString:call[@"url"]];
}

// Gives `item` an SF Symbol and a smaller second line, which is left out
// before macOS 14.4 and may be nil.
static void set_symbol(NSMenuItem *item, NSString *symbol, NSString *detail) {
  // template image, coloured by the menu like the text
  item.image = [NSImage imageWithSystemSymbolName:symbol accessibilityDescription:nil];
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
  // macOS 27 hides menu images unless asked not to
  if (@available(macOS 27.0, *)) {
    item.preferredImageVisibility = NSMenuItemImageVisibilityVisible;
  }
#endif
  if (@available(macOS 14.4, *)) {
    item.subtitle = detail;
  }
}

// Adds the line about recording calls: a symbol, text and optional detail.
static void add_status(NSMenu *menu, NSDictionary *status) {
  NSMenuItem *item = [menu addItemWithTitle:status[@"text"] action:nil keyEquivalent:@""];
  set_symbol(item, status[@"symbol"], status[@"detail"]);
}

// Adds a warning about a missing permission. A click opens the page of System
// Settings it names, or runs the action Rust handles.
static void add_warning(NSMenu *menu, NSDictionary *warning) {
  NSString *url = warning[@"url"];
  NSMenuItem *item = add_item(menu, warning[@"text"], url != nil ? @selector(openTarget:) : @selector(menuAction:));
  item.representedObject = url != nil ? [NSURL URLWithString:url] : warning[@"action"];
  set_symbol(item, @"exclamationmark.triangle", warning[@"detail"]);
}

// The menu content from Rust, or nil if it isn't available yet.
static NSDictionary *menu_model(void) {
  char *json = gMenuModel == NULL ? NULL : gMenuModel();
  if (json == NULL) {
    return nil;
  }
  NSData *data = [NSData dataWithBytes:json length:strlen(json)];
  gFreeModel(json);
  return [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
}

// Returns `value` unless it is JSON null, which arrives as NSNull.
static id non_null(id value) { return value == [NSNull null] ? nil : value; }

// Fills `menu` from Rust's model plus the fixed items. Main thread only.
static void build_menu(NSMenu *menu) {
  [menu removeAllItems];
  NSDictionary *model = menu_model();

  NSArray *warnings = model[@"warnings"];
  for (NSDictionary *warning in warnings) {
    add_warning(menu, warning);
  }
  if (warnings.count > 0) {
    [menu addItem:[NSMenuItem separatorItem]];
  }
  NSDictionary *status = non_null(model[@"status"]);
  if (status != nil) {
    add_status(menu, status);
    [menu addItem:[NSMenuItem separatorItem]];
  }
  for (NSDictionary *section in model[@"sections"]) {
    add_label(menu, section[@"title"]);
    for (NSDictionary *call in section[@"calls"]) {
      add_call(menu, call);
    }
    [menu addItem:[NSMenuItem separatorItem]];
  }
  NSString *empty = model == nil ? @"Loading calendar…" : non_null(model[@"empty"]);
  if (empty != nil) {
    add_label(menu, empty);
  }
  // "this call" once the call the alerts are for has started
  int64_t target = atomic_load(&gDismissTarget);
  bool started = target != 0 && target <= (int64_t)[NSDate date].timeIntervalSince1970;
  NSMenuItem *alert =
      add_item(menu, started ? @"Alert this call" : @"Alert next call", @selector(dismissCall:));
  set_switch(alert, atomic_load(&gDismissedTs) == 0);

  NSDictionary *transcripts = non_null(model[@"transcripts"]);
  if (transcripts != nil) {
    // during a call the switch stops or resumes that call's recording
    NSNumber *thisCall = non_null(transcripts[@"thisCall"]);
    NSString *title = thisCall != nil ? @"Transcribe this call" : @"Transcribe next call";
    bool on = thisCall != nil ? thisCall.boolValue : [transcripts[@"enabled"] boolValue];
    set_switch(add_action(menu, title, @"toggle-transcribe"), on);
  }
  if (model != nil) {
    set_switch(add_action(menu, @"Show title in menu bar", @"toggle-title"), [model[@"showTitle"] boolValue]);
  }
  [menu addItem:[NSMenuItem separatorItem]];

  NSString *last = non_null(transcripts[@"last"]);
  if (last != nil) {
    NSMenuItem *item = add_item(menu, @"Open last transcript", @selector(openTarget:));
    item.representedObject = [NSURL fileURLWithPath:last];
    [menu addItem:[NSMenuItem separatorItem]];
  }

  add_item(menu, @"View Log", @selector(openLog:));
  add_item(menu, @"Check audio", @selector(checkAudio:));
  add_item(menu, @"About Nextcall", @selector(openGitHub:));
  [menu addItem:[NSMenuItem separatorItem]];
  // nil target: the responder chain routes terminate: to NSApp.
  [menu addItemWithTitle:@"Quit Nextcall" action:@selector(terminate:) keyEquivalent:@""];
}

// Creates the status item with its menu and runs the AppKit event loop.
// Must be called on the main thread; never returns ("Quit" terminates the
// process via NSApp terminate:).
void tray_run(void) {
  @autoreleasepool {
    NSApplication *app = [NSApplication sharedApplication];
    // Accessory: menu bar presence only, no Dock icon or app menu.
    [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

    gStatusItem = [[NSStatusBar systemStatusBar]
        statusItemWithLength:NSVariableStatusItemLength];

    // Template image: menu bar recolors it for light/dark. 36px PNG shown
    // at 18pt, i.e. @2x. Nil-safe: property sets on nil are no-ops.
    gIdleIcon = [[NSBundle mainBundle] imageForResource:@"tray-icon"];
    gIdleIcon.size = NSMakeSize(18, 18);
    gIdleIcon.template = YES;
    render();

    gMenuActions = [[NCMenuActions alloc] init];
    NSMenu *menu = [[NSMenu alloc] init];
    menu.delegate = gMenuActions;
    gStatusItem.menu = menu;

    [app run];
  }
}

// Updates the status item text. Thread-safe: hops to the main queue, so it
// may be called from Rust worker threads (and before tray_run - the update is
// applied once the loop starts).
void tray_set_title(const char *title) {
  @autoreleasepool {
    // Copy to NSString now: the char* is only valid for this call.
    NSString *text = @(title);
    dispatch_async(dispatch_get_main_queue(), ^{
      gTitle = text;
      render();
    });
  }
}

// Arms the "Alert next call" menu item with the current call's start unix time
// (0 = no call: the item is disabled), clearing a dismissal that no longer
// refers to it — how a dismissal expires when the next call changes. Called
// from Rust every tick.
void tray_set_dismiss_target(int64_t start_ts) {
  atomic_store(&gDismissTarget, start_ts);
  int64_t stale = atomic_load(&gDismissedTs);
  if (stale != 0 && stale != start_ts) {
    // CAS: only clear the stale value we saw, never a racing fresh click
    atomic_compare_exchange_strong(&gDismissedTs, &stale, 0);
  }
  dispatch_async(dispatch_get_main_queue(), ^{
    render();
  });
}

// Shows/hides the fetch-failure warning triangle. Thread-safe, same
// main-queue rules as tray_set_title; called from Rust every fetch cycle, so
// it only re-renders on an actual state change.
void tray_set_warning(bool warning) {
  dispatch_async(dispatch_get_main_queue(), ^{
    if (gWarning != warning) {
      gWarning = warning;
      render();
    }
  });
}

// Shows/hides the triangle for a missing permission. Thread-safe, same
// main-queue rules as tray_set_title; only re-renders on a change.
void tray_set_permission_warning(bool missing) {
  dispatch_async(dispatch_get_main_queue(), ^{
    if (gNeedsPermission != missing) {
      gNeedsPermission = missing;
      render();
    }
  });
}

// Shows/hides the microphone icon. Thread-safe, same main-queue rules as
// tray_set_title.
void tray_set_recording(bool recording) {
  dispatch_async(dispatch_get_main_queue(), ^{
    if (gRecording != recording) {
      gRecording = recording;
      render();
    }
  });
}

// Registers the functions behind the menu: `model` returns its content as JSON
// (called on the main thread each time the menu opens), `free_model` releases
// that string, and `action` receives clicks. Called once from Rust at startup.
void tray_set_menu(char *(*model)(void), void (*free_model)(char *), void (*action)(const char *)) {
  dispatch_async(dispatch_get_main_queue(), ^{
    gMenuModel = model;
    gFreeModel = free_model;
    gMenuAction = action;
  });
}

// The start unix time of the call whose alerts the user turned off in the menu
// (0 = none).
// Polled from Rust each tick and matched against the current next call there
// before suppressing alerts, so a stale value is harmless.
int64_t tray_dismissed_ts(void) { return atomic_load(&gDismissedTs); }

// Registers the function the "Check audio" menu item runs (on a background
// queue, since it blocks while speaking). Called once from Rust at startup;
// the item is disabled until then.
void tray_set_check_audio(void (*callback)(void)) {
  dispatch_async(dispatch_get_main_queue(), ^{
    gCheckAudio = callback;
  });
}

// Records the path opened by the "View Log" menu item. Thread-safe, same
// main-queue rules as tray_set_title; called once from Rust at startup.
void tray_set_log_path(const char *path) {
  @autoreleasepool {
    NSString *text = @(path);
    dispatch_async(dispatch_get_main_queue(), ^{
      gLogPath = text;
    });
  }
}
