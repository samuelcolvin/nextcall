// Call recording: the user's microphone and, separately, everything the Mac
// plays (a CoreAudio process tap), so the two sides of a call never mix.
//
// Exposed to Rust in src/audio.rs. Samples are handed over as they arrive;
// resampling, timing and files are Rust's job. All functions must be called from
// one thread; the callback runs on CoreAudio's realtime threads.
//
// Foot-gun: when macOS denies a permission it reports no error, it just
// delivers silence.
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>

// Which side of the call samples belong to; matches `Track` in src/audio.rs.
enum { TRACK_MICROPHONE = 0, TRACK_SYSTEM = 1 };

// Receives mono samples. `sample_time` counts frames on the device's clock and
// `seconds` is the same instant on recorder_clock()'s; `rate` is the rate the
// device claims, which can be wrong after a device switch.
typedef void (*recorder_callback)(int track, const float *samples, uint32_t frames, double sample_time, double seconds,
                                  double rate);

static recorder_callback gCallback = NULL;

// One running input: a device and our callback on it.
typedef struct {
    AudioObjectID device;
    AudioDeviceIOProcID proc;
} input_t;

static input_t gMicrophone = {0, NULL};
static input_t gSystem = {0, NULL};
static AudioObjectID gTap = 0;

// Seconds on the clock audio timestamps use. It stops while the Mac sleeps.
double recorder_clock(void) { return AudioConvertHostTimeToNanos(AudioGetCurrentHostTime()) / 1e9; }

static AudioObjectPropertyAddress address_of(AudioObjectPropertySelector selector, AudioObjectPropertyScope scope) {
    return (AudioObjectPropertyAddress){selector, scope, kAudioObjectPropertyElementMain};
}

// The default input device, or 0 if there is no microphone.
static AudioObjectID default_microphone(void) {
    AudioObjectPropertyAddress address =
        address_of(kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal);
    AudioObjectID device = 0;
    UInt32 size = sizeof(device);
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size, &device);
    return device;
}

// Mixes the first two channels to mono and passes the result on. Only two,
// because averaging in the silent inputs of a big audio interface would make a
// microphone on one of them very quiet. Realtime thread: no allocation here.
static void deliver(int track, const AudioBufferList *input, const AudioTimeStamp *time, double rate) {
    enum { MAX_FRAMES = 4096 };
    float mono[MAX_FRAMES];
    if (input->mNumberBuffers == 0 || input->mBuffers[0].mData == NULL) {
        return;
    }
    const AudioBuffer *first = &input->mBuffers[0];
    UInt32 stride = MAX(first->mNumberChannels, 1);
    UInt32 frames = first->mDataByteSize / sizeof(float) / stride;
    const float *left = first->mData;
    const float *right = left;
    UInt32 rightStride = stride;
    if (stride > 1) {
        right = left + 1; // interleaved
    } else if (input->mNumberBuffers > 1 && input->mBuffers[1].mData != NULL &&
               input->mBuffers[1].mDataByteSize == first->mDataByteSize) {
        right = input->mBuffers[1].mData; // one buffer per channel
        rightStride = MAX(input->mBuffers[1].mNumberChannels, 1);
    }
    double seconds = AudioConvertHostTimeToNanos(time->mHostTime) / 1e9;
    for (UInt32 start = 0; start < frames; start += MAX_FRAMES) {
        UInt32 count = MIN(frames - start, MAX_FRAMES);
        for (UInt32 i = 0; i < count; i++) {
            mono[i] = (left[(start + i) * stride] + right[(start + i) * rightStride]) / 2;
        }
        gCallback(track, mono, count, time->mSampleTime + start, seconds + start / rate, rate);
    }
}

// Starts delivering `device`'s input as `track`. False if it has no float
// input or can't be started.
static bool start_input(input_t *input, AudioObjectID device, int track) {
    AudioStreamBasicDescription format = {0};
    UInt32 size = sizeof(format);
    AudioObjectPropertyAddress address = address_of(kAudioDevicePropertyStreamFormat, kAudioObjectPropertyScopeInput);
    if (device == 0 || AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &format) != noErr ||
        !(format.mFormatFlags & kAudioFormatFlagIsFloat) || format.mBitsPerChannel != 32 || format.mSampleRate <= 0) {
        return false;
    }
    double rate = format.mSampleRate;
    AudioDeviceIOProcID proc = NULL;
    // no queue: the block runs directly on the realtime thread
    OSStatus status = AudioDeviceCreateIOProcIDWithBlock(
        &proc, device, NULL,
        ^(__unused const AudioTimeStamp *now, const AudioBufferList *data, const AudioTimeStamp *time,
          __unused AudioBufferList *output, __unused const AudioTimeStamp *outputTime) {
          deliver(track, data, time, rate);
        });
    if (status != noErr) {
        return false;
    }
    if (AudioDeviceStart(device, proc) != noErr) {
        AudioDeviceDestroyIOProcID(device, proc);
        return false;
    }
    *input = (input_t){device, proc};
    return true;
}

static void stop_input(input_t *input) {
    if (input->proc != NULL) {
        AudioDeviceStop(input->device, input->proc);
        AudioDeviceDestroyIOProcID(input->device, input->proc);
    }
    *input = (input_t){0, NULL};
}

// Starts tapping everything the Mac plays except our own speech. A tap can only
// be read through an aggregate device; it holds just the tap, which then keeps
// working whatever output device the user switches to.
API_AVAILABLE(macos(14.4))
static bool start_system(void) {
    AudioObjectPropertyAddress address =
        address_of(kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyScopeGlobal);
    pid_t pid = getpid();
    AudioObjectID self = 0;
    UInt32 size = sizeof(self);
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(pid), &pid, &size, &self);

    CATapDescription *description =
        [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:self == 0 ? @[] : @[ @(self) ]];
    description.name = @"Nextcall call audio";
    description.privateTap = YES;
    if (AudioHardwareCreateProcessTap(description, &gTap) != noErr) {
        gTap = 0;
        return false;
    }
    NSDictionary *aggregate = @{
        @kAudioAggregateDeviceNameKey : @"Nextcall call audio",
        @kAudioAggregateDeviceUIDKey : NSUUID.UUID.UUIDString,
        @kAudioAggregateDeviceIsPrivateKey : @YES,
        @kAudioAggregateDeviceTapAutoStartKey : @YES,
        @kAudioAggregateDeviceTapListKey : @[ @{
            @kAudioSubTapUIDKey : description.UUID.UUIDString,
            @kAudioSubTapDriftCompensationKey : @YES,
        } ],
    };
    AudioObjectID device = 0;
    if (AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggregate, &device) != noErr) {
        return false;
    }
    if (!start_input(&gSystem, device, TRACK_SYSTEM)) {
        AudioHardwareDestroyAggregateDevice(device);
        return false;
    }
    return true;
}

// Stops recording and releases everything. Safe to call when not recording.
void recorder_stop(void) {
    stop_input(&gMicrophone);
    AudioObjectID aggregate = gSystem.device;
    stop_input(&gSystem);
    if (aggregate != 0) {
        AudioHardwareDestroyAggregateDevice(aggregate);
    }
    if (gTap != 0) {
        if (@available(macOS 14.4, *)) {
            AudioHardwareDestroyProcessTap(gTap);
        }
        gTap = 0;
    }
}

// Records from `device` (a CoreAudio ID), or from the default microphone if it
// is 0 or unusable. Does nothing if that is already the one in use, so it can be
// called repeatedly to follow the call app's choice. False if none works.
bool recorder_use_microphone(uint32_t device) {
    AudioObjectID fallback = default_microphone();
    AudioObjectID wanted = device != 0 ? device : fallback;
    if (gMicrophone.device == wanted && wanted != 0) {
        return true;
    }
    stop_input(&gMicrophone);
    return start_input(&gMicrophone, wanted, TRACK_MICROPHONE) ||
           start_input(&gMicrophone, fallback, TRACK_MICROPHONE);
}

// Starts recording both sides, delivering samples to `callback`. Returns 0, or
// 1 if this macOS is too old, 2 if the Mac's sound can't be recorded. Having no
// microphone is not an error: the other side is still worth recording.
int recorder_start(recorder_callback callback, uint32_t microphone) {
    recorder_stop();
    gCallback = callback;
    if (@available(macOS 14.4, *)) {
        // microphone first: it registers us with CoreAudio, which the tap needs
        // in order to leave our own speech out
        recorder_use_microphone(microphone);
        if (start_system()) {
            return 0;
        }
        recorder_stop();
        return 2;
    }
    return 1;
}

// Whether we may use the microphone: 0 not asked yet, 1 yes, 2 no. macOS has
// no such question for recording the Mac's sound.
int recorder_microphone_permission(void) {
    switch ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio]) {
    case AVAuthorizationStatusAuthorized:
        return 1;
    case AVAuthorizationStatusNotDetermined:
        return 0;
    default:
        return 2;
    }
}

// Makes macOS show its microphone and system audio prompts now, instead of
// during the first call. They only appear if never answered before. Blocks for a
// second. Must not be called while recording.
void recorder_request_permissions(recorder_callback callback) {
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(__unused BOOL granted){}];
    if (@available(macOS 14.4, *)) {
        gCallback = callback;
        start_system();
        [NSThread sleepForTimeInterval:1];
        recorder_stop();
    }
}
