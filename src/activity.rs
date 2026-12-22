//! Call-activity detection: is the user already on a call? Backed by
//! `src/native/camera.m` (CoreMediaIO) and `src/native/microphone.m` (CoreAudio).
//!
//! Used to skip nags/speech when the user has joined, including audio-only calls,
//! and by [`crate::calls`] to see which app is on a call.

use serde::Deserialize;
use std::ffi::{CStr, c_char};

unsafe extern "C" {
    fn camera_is_active() -> bool;
    fn microphone_is_active() -> bool;
    fn microphone_apps() -> *mut c_char;
    fn native_free(string: *mut c_char);
}

/// Returns true if any camera or microphone is in use by another process, i.e.
/// the user is likely on a call. Enumerates devices/processes, so avoid hot loops.
/// Foot-gun: any capture counts (dictation, voice memos), not just call apps.
pub fn in_call() -> bool {
    // camera first: the stronger signal, and short-circuits the mic check
    // SAFETY: both take no arguments and only query the system
    unsafe { camera_is_active() || microphone_is_active() }
}

/// A process using the microphone.
#[derive(Debug, Deserialize)]
pub struct MicrophoneUser {
    /// Bundle ID, often a helper's: "com.google.Chrome.helper".
    pub bundle: String,
    /// CoreAudio ID of the microphone, 0 if unknown.
    pub device: u32,
}

/// Every process using the microphone, except our own. Always empty before
/// macOS 14.2, which can't tell who is using it.
pub fn microphone_users() -> Vec<MicrophoneUser> {
    // SAFETY: the result is NULL or a C string we own and free once
    let json = unsafe {
        let raw = microphone_apps();
        if raw.is_null() {
            return Vec::new();
        }
        let json = CStr::from_ptr(raw).to_string_lossy().into_owned();
        native_free(raw);
        json
    };
    serde_json::from_str(&json).unwrap_or_default()
}
