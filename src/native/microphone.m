// Microphone-activity detection via the CoreAudio hardware C API.
//
// Exposed to Rust as microphone_is_active() and microphone_apps() (declared in
// src/activity.rs).
// Complements camera detection: audio-only calls never turn the camera on.
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#include <stdbool.h>
#include <stdlib.h>
#include <unistd.h>

// Fetches a variable-length array property of `object` into a malloc'd buffer
// (caller frees), storing the element count in `count`. Returns NULL on error
// or when the array is empty.
static void *copy_array_property(AudioObjectID object, AudioObjectPropertySelector selector,
                                 AudioObjectPropertyScope scope, UInt32 elementSize, UInt32 *count) {
    AudioObjectPropertyAddress address = {selector, scope, kAudioObjectPropertyElementMain};
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(object, &address, 0, NULL, &size) != noErr || size == 0) {
        return NULL;
    }
    void *data = malloc(size);
    if (data == NULL) {
        return NULL;
    }
    if (AudioObjectGetPropertyData(object, &address, 0, NULL, &size, data) != noErr) {
        free(data);
        return NULL;
    }
    *count = size / elementSize;
    return data;
}

// Reads a UInt32 property of `object`, returning `fallback` on error.
static UInt32 get_u32_property(AudioObjectID object, AudioObjectPropertySelector selector,
                               AudioObjectPropertyScope scope, UInt32 fallback) {
    AudioObjectPropertyAddress address = {selector, scope, kAudioObjectPropertyElementMain};
    UInt32 value = 0;
    UInt32 size = sizeof(value);
    if (AudioObjectGetPropertyData(object, &address, 0, NULL, &size, &value) != noErr) {
        return fallback;
    }
    return value;
}

// macOS 14.2+: true if any other process is capturing audio input. Per-process
// state is exact, unlike the device flag below, which can't tell input from
// output on combined devices (AirPods, headsets).
API_AVAILABLE(macos(14.2))
static bool any_process_running_input(void) {
    UInt32 count = 0;
    AudioObjectID *processes = copy_array_property(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                                                   kAudioObjectPropertyScopeGlobal, sizeof(AudioObjectID), &count);
    if (processes == NULL) {
        return false;
    }
    pid_t self = getpid();
    bool active = false;
    for (UInt32 i = 0; i < count && !active; i++) {
        // ignore ourselves, in case audio playback ever opens an input stream
        if ((pid_t)get_u32_property(processes[i], kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, 0) == self) {
            continue;
        }
        active = get_u32_property(processes[i], kAudioProcessPropertyIsRunningInput, kAudioObjectPropertyScopeGlobal,
                                  0) != 0;
    }
    free(processes);
    return active;
}

// Pre-14.2 fallback: true if any input-capable device is running somewhere.
// Foot-gun: a combined device playing output only (e.g. AirPods playing
// music, or our own speech) also counts as running.
static bool any_input_device_running(void) {
    UInt32 count = 0;
    AudioObjectID *devices = copy_array_property(kAudioObjectSystemObject, kAudioHardwarePropertyDevices,
                                                 kAudioObjectPropertyScopeGlobal, sizeof(AudioObjectID), &count);
    if (devices == NULL) {
        return false;
    }
    bool active = false;
    for (UInt32 i = 0; i < count && !active; i++) {
        UInt32 inputStreams = 0;
        void *streams = copy_array_property(devices[i], kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput,
                                            sizeof(AudioStreamID), &inputStreams);
        free(streams);
        if (inputStreams == 0) {
            continue;
        }
        active = get_u32_property(devices[i], kAudioDevicePropertyDeviceIsRunningSomewhere,
                                  kAudioObjectPropertyScopeGlobal, 0) != 0;
    }
    free(devices);
    return active;
}

// Returns the processes capturing audio, ourselves excluded, as a JSON array of
// {"bundle": "us.zoom.xos", "device": 123}, where `device` is the CoreAudio ID of
// the microphone in use (0 if unknown). A browser shows up as its helper
// process. NULL before macOS 14.2. Release with native_free().
char *microphone_apps(void) {
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            NSMutableArray *apps = [NSMutableArray array];
            UInt32 count = 0;
            AudioObjectID *processes =
                copy_array_property(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                                    kAudioObjectPropertyScopeGlobal, sizeof(AudioObjectID), &count);
            for (UInt32 i = 0; processes != NULL && i < count; i++) {
                AudioObjectID process = processes[i];
                AudioObjectPropertyScope global = kAudioObjectPropertyScopeGlobal;
                if ((pid_t)get_u32_property(process, kAudioProcessPropertyPID, global, 0) == getpid() ||
                    get_u32_property(process, kAudioProcessPropertyIsRunningInput, global, 0) == 0) {
                    continue;
                }
                AudioObjectPropertyAddress address = {kAudioProcessPropertyBundleID, global,
                                                      kAudioObjectPropertyElementMain};
                CFStringRef bundle = NULL;
                UInt32 size = sizeof(bundle);
                if (AudioObjectGetPropertyData(process, &address, 0, NULL, &size, &bundle) != noErr || bundle == NULL) {
                    continue;
                }
                UInt32 deviceCount = 0;
                AudioObjectID *devices =
                    copy_array_property(process, kAudioProcessPropertyDevices, kAudioObjectPropertyScopeInput,
                                        sizeof(AudioObjectID), &deviceCount);
                AudioObjectID device = devices != NULL && deviceCount > 0 ? devices[0] : 0;
                free(devices);
                [apps addObject:@{@"bundle" : CFBridgingRelease(bundle), @"device" : @(device)}];
            }
            free(processes);
            NSData *json = [NSJSONSerialization dataWithJSONObject:apps options:0 error:nil];
            return strndup(json.bytes, json.length);
        }
    }
    return NULL;
}

// Releases a string returned by the functions in src/native.
void native_free(char *string) { free(string); }

// Returns true if the microphone is being captured by some process, i.e. a
// call (possibly audio-only) is likely live.
bool microphone_is_active(void) {
    if (@available(macOS 14.2, *)) {
        return any_process_running_input();
    }
    return any_input_device_running();
}
