//! Menu bar status item, backed by the ObjC implementation in
//! `src/native/tray.m` (AppKit `NSStatusItem`).
//!
//! The countdown is plain text (the idle "..." renders as the logo glyph);
//! the menu has a status line plus "Dismiss" (toggles to "Revert dismiss"),
//! "View Log", "Check audio", "About Nextcall" and "Quit". The tray owns the
//! dismiss toggle; Rust polls [`dismissed_ts`] each tick. "Check audio" is
//! the one item that calls back into Rust, via [`set_check_audio`].

use std::ffi::{CString, c_char};

unsafe extern "C" {
    fn tray_run();
    fn tray_set_title(title: *const c_char);
    fn tray_set_status(status: *const c_char);
    fn tray_set_log_path(path: *const c_char);
    fn tray_set_check_audio(callback: extern "C" fn());
    fn tray_set_dismiss_target(start_ts: i64);
    fn tray_dismissed_ts() -> i64;
    fn tray_set_warning(warning: bool);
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

/// Updates the status line at the top of the tray menu (e.g. "Next: standup
/// at 14:00"). Thread-safe like [`set_title`].
pub fn set_status(status: &str) {
    let Ok(status) = CString::new(status) else { return };
    // SAFETY: a valid C string, which the tray copies before returning
    unsafe { tray_set_status(status.as_ptr()) }
}

/// Arms the menu's "Dismiss" item with the current call's start unix time
/// (0 disables it: no upcoming call), also expiring a recorded dismissal that
/// no longer refers to that call. Call every tick so a click always targets
/// the call the user is looking at. Thread-safe.
pub fn set_dismiss_target(start_ts: i64) {
    // SAFETY: passes a number by value
    unsafe { tray_set_dismiss_target(start_ts) }
}

/// The start unix time of the call the user dismissed via the menu, or
/// `None`. The tray owns the dismiss toggle; the caller must match this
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

/// Sets the menu bar text (e.g. "5", "-2", "..."). The tray renders the idle
/// "..." as the logo glyph rather than literal text. Thread-safe: the update
/// is dispatched to the main queue, and is queued if called before [`run`].
pub fn set_title(title: &str) {
    // Interior NULs can't occur in the countdown strings we generate; skip the
    // update rather than panicking if that ever changes.
    let Ok(title) = CString::new(title) else { return };
    // SAFETY: a valid C string, which the tray copies before returning
    unsafe { tray_set_title(title.as_ptr()) }
}
