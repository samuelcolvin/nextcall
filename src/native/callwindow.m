// Reads a call app's windows through the macOS Accessibility API: the same tree
// of names and labels a screen reader gets. Read-only; nothing is clicked.
//
// Exposed to Rust in src/speakers.rs, which works out who is speaking. Needs the
// Accessibility permission. Calls into another app can block, so every read has
// a time limit and a limit on elements.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <stdbool.h>

// Longest wait for one answer from the app, and for a whole snapshot.
static const float ANSWER_TIMEOUT = 0.25;
static const NSTimeInterval SNAPSHOT_TIMEOUT = 1.5;
// Longest text copied from one element.
static const NSUInteger MAX_TEXT = 300;

// Whether we may read other apps' windows.
bool accessibility_allowed(void) { return AXIsProcessTrusted(); }

// Asks for the permission: macOS shows its own prompt, with a button to the
// right page of System Settings.
void accessibility_request(void) {
    AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef) @{(__bridge id)kAXTrustedCheckOptionPrompt : @YES});
}

// Limits shared by all elements of one snapshot.
typedef struct {
    int elements;      // how many more may be read from this window
    CFAbsoluteTime end; // when to give up
} budget_t;

// One attribute, or nil if the element doesn't have it.
static id get(AXUIElementRef element, NSString *name) {
    CFTypeRef value = NULL;
    AXUIElementCopyAttributeValue(element, (__bridge CFStringRef)name, &value);
    return CFBridgingRelease(value);
}

// `value` if it's non-empty text, shortened; otherwise nil.
static NSString *text(id value) {
    if (![value isKindOfClass:NSString.class] || [value length] == 0) {
        return nil;
    }
    if ([value length] <= MAX_TEXT) {
        return value;
    }
    // don't cut an emoji in half, which wouldn't survive conversion to JSON
    NSRange end = [value rangeOfComposedCharacterSequenceAtIndex:MAX_TEXT];
    return [value substringToIndex:end.location];
}

// Copies an element and everything below it as nested dictionaries with the
// one-letter keys of `AxNode` in src/speakers.rs.
static NSDictionary *copy_element(AXUIElementRef element, int depth, budget_t *budget) {
    static NSArray *names;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      names = @[
          @"AXRole", @"AXSubrole", @"AXDescription", @"AXTitle", @"AXValue", @"AXDOMIdentifier", @"AXIdentifier",
          @"AXDOMClassList", @"AXSize", @"AXChildren"
      ];
    });
    budget->elements--;
    CFArrayRef raw = NULL;
    // one round trip for everything; attributes it lacks come back as errors
    AXUIElementCopyMultipleAttributeValues(element, (__bridge CFArrayRef)names, 0, &raw);
    NSArray *values = CFBridgingRelease(raw);
    if (values.count != names.count) {
        return @{@"r" : @""};
    }

    NSString *role = text(values[0]) ?: @"";
    NSMutableDictionary *node = [@{@"r" : role} mutableCopy];
    node[@"s"] = text(values[1]);
    node[@"d"] = text(values[2]);
    node[@"t"] = text(values[3]);
    // never copy what the user is typing
    if (![role isEqualToString:@"AXTextField"] && ![role isEqualToString:@"AXTextArea"]) {
        node[@"v"] = text(values[4]);
    }
    node[@"i"] = text(values[5]) ?: text(values[6]);
    if ([values[7] isKindOfClass:NSArray.class] && [values[7] count] > 0) {
        node[@"c"] = values[7];
    }
    // only Zoom's video tiles need a size: the big one is the speaker's
    CGSize size;
    if ([role isEqualToString:@"AXTabGroup"] && CFGetTypeID((__bridge CFTypeRef)values[8]) == AXValueGetTypeID() &&
        AXValueGetValue((__bridge AXValueRef)values[8], kAXValueTypeCGSize, &size)) {
        node[@"w"] = @((int)size.width);
        node[@"h"] = @((int)size.height);
    }
    if ([role isEqualToString:@"AXWebArea"]) {
        id url = get(element, @"AXURL");
        node[@"u"] = [url isKindOfClass:NSURL.class] ? [url absoluteString] : nil;
    }

    if (depth > 0 && [values[9] isKindOfClass:NSArray.class]) {
        NSMutableArray *children = [NSMutableArray array];
        for (id child in values[9]) {
            if (budget->elements <= 0 || CFAbsoluteTimeGetCurrent() > budget->end) {
                break;
            }
            [children addObject:copy_element((__bridge AXUIElementRef)child, depth - 1, budget)];
        }
        if (children.count > 0) {
            node[@"k"] = children;
        }
    }
    return node;
}

// The app's windows. Zoom leaves a full-screen window, or one on another
// desktop, out of its window list but still has it among its children.
static NSArray *windows_of(AXUIElementRef app) {
    NSMutableArray *windows = [NSMutableArray array];
    for (NSString *source in @[ @"AXWindows", @"AXChildren" ]) {
        NSArray *found = get(app, source);
        if (![found isKindOfClass:NSArray.class]) {
            continue;
        }
        for (id element in found) {
            NSString *role = text(get((__bridge AXUIElementRef)element, @"AXRole"));
            if ([role isEqualToString:@"AXWindow"] && ![windows containsObject:element]) {
                [windows addObject:element];
            }
        }
    }
    return windows;
}

// Snapshots the windows of the running app `bundle` whose title or identifier
// matches the regular expression `pattern` (empty for all), as a JSON array of trees, reading at
// most `elements` elements in each. Chromium builds its page's tree only when an
// assistive app asks, so the first snapshot of a browser can lack the page.
// NULL if the app isn't running. Release with native_free().
char *callwindow_snapshot(const char *bundle, const char *pattern, int elements) {
    @autoreleasepool {
        NSRunningApplication *running =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@(bundle)].firstObject;
        // nil for an empty pattern, which matches every window
        NSRegularExpression *regex = [NSRegularExpression regularExpressionWithPattern:@(pattern) options:0 error:nil];
        if (running == nil) {
            return NULL;
        }
        AXUIElementRef app = AXUIElementCreateApplication(running.processIdentifier);
        AXUIElementSetMessagingTimeout(app, ANSWER_TIMEOUT);
        CFAbsoluteTime end = CFAbsoluteTimeGetCurrent() + SNAPSHOT_TIMEOUT;
        NSMutableArray *trees = [NSMutableArray array];
        for (id window in windows_of(app)) {
            NSString *title = text(get((__bridge AXUIElementRef)window, @"AXTitle")) ?: @"";
            NSString *identifier = text(get((__bridge AXUIElementRef)window, @"AXIdentifier")) ?: @"";
            bool matches = regex == nil || [regex firstMatchInString:title options:0 range:NSMakeRange(0, title.length)] != nil ||
                           [regex firstMatchInString:identifier options:0 range:NSMakeRange(0, identifier.length)] != nil;
            if (!matches) {
                continue;
            }
            // Electron honours the first of these and Chrome the second. Asked
            // only once a call window is found, and undone by callwindow_release.
            AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
            AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
            budget_t budget = {elements, end};
            [trees addObject:copy_element((__bridge AXUIElementRef)window, 60, &budget)];
        }
        CFRelease(app);
        NSData *json = [NSJSONSerialization dataWithJSONObject:trees options:0 error:nil];
        return json == nil ? NULL : strndup(json.bytes, json.length);
    }
}

// Tells the app `bundle` we've finished reading it. While asked for its full
// tree, Chrome does extra work and can animate windows less smoothly.
void callwindow_release(const char *bundle) {
    @autoreleasepool {
        for (NSRunningApplication *running in
             [NSRunningApplication runningApplicationsWithBundleIdentifier:@(bundle)]) {
            AXUIElementRef app = AXUIElementCreateApplication(running.processIdentifier);
            AXUIElementSetMessagingTimeout(app, ANSWER_TIMEOUT);
            AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanFalse);
            AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanFalse);
            CFRelease(app);
        }
    }
}
