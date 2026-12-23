//! Menu bar status item, backed by the ObjC implementation in
//! `src/native/tray.m` (AppKit `NSStatusItem`).
//!
//! The menu bar text comes from [`crate::menu`] (the idle "..." renders as the
//! logo alone). The menu is rebuilt each time it opens: today's calls and the
//! transcript switches from the JSON [`set_menu`]'s callback returns, plus fixed
//! items. The tray owns the "Alert next call" switch; Rust polls [`dismissed_ts`]
//! each tick for the call it was turned off for.

use std::ffi::{CString, c_char};

unsafe extern "C" {
    fn tray_run();
    fn tray_set_title(title: *const c_char);
    fn tray_set_log_path(path: *const c_char);
    fn tray_set_check_audio(callback: extern "C" fn());
    fn tray_set_dismiss_target(start_ts: i64);
    fn tray_dismissed_ts() -> i64;
    fn tray_set_warning(warning: bool);
    fn tray_set_recording(recording: bool);
    fn tray_set_permission_warning(missing: bool);
    fn tray_set_menu(
        model: extern "C" fn() -> *mut c_char,
        free_model: extern "C" fn(*mut c_char),
        action: extern "C" fn(*const c_char),
    );
}

/// Creates the status item and runs the AppKit event loop. Never returns:
/// "Quit" terminates the process. Must be called on the main thread.
pub fn run() -> ! {
    // SAFETY: the caller is on the main thread, as documented; AppKit checks it
    unsafe { tray_run() }
    unreachable!("tray_run only returns when the app is terminating")
}

/// Tells the tray where this run's log file lives, so the menu's "View Log"
/// item can open it. Call once at startup; until then the item does nothing.
/// Thread-safe like [`set_title`].
pub fn set_log_path(path: &str) {
    let Ok(path) = CString::new(path) else { return };
    // SAFETY: a valid C string, which the tray copies before returning
    unsafe { tray_set_log_path(path.as_ptr()) }
}

/// Registers the function the menu's "Check audio" item runs; the item is
/// disabled until then. The tray calls it on a background queue (never the
/// main thread), so blocking on speech is fine, but it must never panic
/// across the FFI boundary. Call once at startup. Thread-safe.
pub fn set_check_audio(callback: extern "C" fn()) {
    // SAFETY: a plain function pointer, valid for the life of the program
    unsafe { tray_set_check_audio(callback) }
}

/// Arms the menu's "Alert next call" switch with the current call's start unix time
/// (0 disables it: no upcoming call), also expiring a recorded dismissal that
/// no longer refers to that call. Call every tick so a click always targets
/// the call the user is looking at. Thread-safe.
pub fn set_dismiss_target(start_ts: i64) {
    // SAFETY: passes a number by value
    unsafe { tray_set_dismiss_target(start_ts) }
}

/// The start unix time of the call whose alerts the user turned off with the
/// menu's "Alert next call" switch, or `None`. The tray owns the switch; the caller must match this
/// against the *current* next call — a stale value (the call changed while we
/// slept) must be ignored, never applied to a different call. Thread-safe.
pub fn dismissed_ts() -> Option<i64> {
    // SAFETY: only reads an atomic
    match unsafe { tray_dismissed_ts() } {
        0 => None,
        ts => Some(ts),
    }
}

/// Shows/hides the warning triangle next to the countdown/logo, indicating
/// calendar fetches are failing (details go to the log, not a notification).
/// Call every fetch cycle with the current outcome so the icon self-clears
/// once requests recover. Thread-safe like [`set_title`].
pub fn set_warning(warning: bool) {
    // SAFETY: passes a bool by value
    unsafe { tray_set_warning(warning) }
}

/// Shows a warning triangle beside the logo while a permission is missing; the
/// menu says which. Cheap to call with an unchanged value. Thread-safe like
/// [`set_title`].
pub fn set_permission_warning(missing: bool) {
    // SAFETY: passes a bool by value
    unsafe { tray_set_permission_warning(missing) }
}

/// Shows the microphone icon while a call is being recorded. Thread-safe like
/// [`set_title`].
pub fn set_recording(recording: bool) {
    // SAFETY: passes a bool by value
    unsafe { tray_set_recording(recording) }
}

/// Connects the menu to its content. `model` returns the JSON to show and runs on
/// the main thread each time the menu opens, so it must be quick; `free_model`
/// releases that string; `action` receives the name of a clicked switch. None of
/// them may panic. Call once at startup. Thread-safe.
pub fn set_menu(
    model: extern "C" fn() -> *mut c_char,
    free_model: extern "C" fn(*mut c_char),
    action: extern "C" fn(*const c_char),
) {
    // SAFETY: plain function pointers, valid for the life of the program
    unsafe { tray_set_menu(model, free_model, action) }
}

/// Sets the menu bar text (e.g. "Ana 1:1, 5m", "-2", "..."). The tray renders the idle
/// "..." as the logo glyph rather than literal text. Thread-safe: the update
/// is dispatched to the main queue, and is queued if called before [`run`].
pub fn set_title(title: &str) {
    // Interior NULs can't occur in the countdown strings we generate; skip the
    // update rather than panicking if that ever changes.
    let Ok(title) = CString::new(title) else { return };
    // SAFETY: a valid C string, which the tray copies before returning
    unsafe { tray_set_title(title.as_ptr()) }
}
