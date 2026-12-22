# Agent instructions

This file gives agents the commands, architecture and rules for working in this repository.
Correct anything here that your change makes out of date, in the same change.

## Project Overview

Nextcall is a macOS menu bar application written in Rust that monitors your calendar for upcoming video calls and provides timely notifications. It displays a countdown in the system tray and sends alerts when meetings are about to start or are already in progress. Notifications use both system Notifications and audio announcement.

## Commands

```bash
cargo build          # build the development version
make format          # cargo fmt
make lint            # check formatting, clippy on all targets with -D warnings, and cargo deny
make test            # cargo test
make all             # format, lint and test
make install-hooks   # run the checks in .pre-commit-config.yaml on each commit, with prek
./build.sh           # build nextcall_dev.app; notifications don't work from the bare binary
```

Run `make format` and `make lint` after every Rust change, and `make test` before finishing.
`make lint` needs `cargo install cargo-deny`.

## Working on a task

- When the user asks a question, answer it rather than treating it as an instruction to change code.
- If a task seems to need a feature, option or dependency the user did not ask for, ask before adding it.
- The repository is public. Never put real names, meeting titles, calendar URLs or keys in code, tests, commits or
  pull requests; make up names for tests.
- Never log a secret or the calendar URL. Only its host is shown.

## Code style

Prefer expressions: end a function or block in one `if` or `match` that yields the value, not an early `return`
followed by a tail.

```rust
// prefer
if cond { a } else { b }

// over
if cond {
    return a;
}
b
```

This matters most for long `if … else if … else` chains. Use an early `return` where it makes the control flow simpler,
such as guard clauses at the top of a function, `let … else`, or inside a loop.

Avoid needless allocation: return `&str` or `Cow<str>` when the caller doesn't need a `String`, and don't `clone` or
`format!` a value only to read it. Keep the copy if avoiding it makes the code harder to follow.

Clippy's `pedantic` group and the lints in `Cargo.toml` are errors in `make lint`:

- Silence a lint with `#[expect(lint, reason = "...")]` on the smallest item, never `#[allow]`.
- No `unwrap` outside tests: return an error, or use `expect` with a message saying why it can't fail.
- Log with `tracing`, not `println!` or `eprintln!`.
- Import what you use: at most one module in a path, `fs::read` rather than `std::fs::read`.

Every `unsafe` block has a `// SAFETY:` comment saying why it is sound. Keep `unsafe` in the thin modules that wrap
`src/native/`, so the rest of the code is safe Rust.

## Docstrings and comments

- Every file starts with a `//!` module doc saying what it contains.
- Every struct, enum and function has a docstring: what it is for, how it is used, and any foot-gun. Self-explanatory
  trait implementation methods don't need one.
- Don't restate the signature. Add an `# Arguments` section only when the parameters need explaining.
- Function and struct docstrings are at most about 5 lines. Comments and field docstrings are 1 line, 3 at most.
- Comment code that is complex or surprising.
- Only public items get examples, of at most 8 lines, and they must run as tests. Never add an ignored example.
- Correct an outdated comment or docstring when you find one, and add missing ones.

## Testing

- Include a regression test with every behaviour change and bug fix.
- Keep decisions in pure functions that take the time and state as arguments, as `logic::step` does, so tests need no
  clock, network or macOS API.
- Unit tests go in `mod tests` at the end of the file they test.
- Tests must pass on a CI machine: no network, microphone, calendar or permissions.
- The Objective-C code has no tests. After changing it, or anything the menu shows, run `./build.sh` and check the
  real app.

CI (`.github/workflows/ci.yml`) has a `lint` job, which runs every hook in `.pre-commit-config.yaml` (`make lint`,
zizmor, codespell and yamlfmt among them), and a `test` job, which runs `make test`. `check` requires both.

## Configuration

The app requires a `nextcall.toml` configuration file, which should be placed either in:
- The current working directory, or
- The home directory (`~/nextcall.toml`)

Configuration format:
```toml
ical_url = "https://your-calendar-ics-url"
voice = "Freya"      # Optional Phonon voice (any Gradium catalog name), this is the default
say = false          # Optional, true forces the macOS `say` command
```

## Architecture

All macOS interaction is implemented in Objective-C (`src/native/*.m`), exposed to Rust as plain C functions and compiled into the cargo build by `build.rs` via the `cc` crate. Only C types (UTF-8 strings, bools, and one plain function pointer for the "Check audio" callback) cross the boundary. Rust modules (`notifications.rs`, `activity.rs`, `tray.rs`) are thin FFI wrappers.

### Main Entry Point (`src/main.rs`)
The main thread runs the AppKit event loop (`tray::run`, never returns; the "Quit" menu item terminates the process). Before that it loads config, registers for notifications, and spawns the background loop, which is almost stateless — its only state is the `CalendarFeed` cache and the previous tick's timestamp:
1. Ask the feed for the calendar (cached; network at most once per TTL), ~20s before the scheduled tick so fetch latency never delays an alert
2. Read the tray's dismiss toggle and call activity (camera or mic in use), then let the pure `logic::step(cal, now, prev_tick, in_call, dismissed)` decide display, status, alert and sleep
3. Apply the side effects (tray, notification + speech) and sleep until the next tick (wall-clock deadlines, so system sleep and blocking speech don't skew the schedule)

### Core Business Logic (`src/logic.rs`)
`step()` is a pure function of `(cal, now, prev_tick, in_call, dismissed)` — no clock, no IO — returning what the tray shows, the menu status line, an alert if one is due, and how long to sleep. Key rules:
- **Alerts are boundary crossings**: alert instants are start + k minutes (k = 0..10); one fires iff it lies in `(prev_tick, now]` — exactly-once by construction, no dedup state. Nags (k ≥ 1) are suppressed once the user is in a call (camera or mic active); the start alert always notifies (speech is skipped when in a call)
- **Dismiss**: the tray menu's "Dismiss" item mutes all alerts for the current call, and flips to "Revert dismiss" to undo. The tray owns the toggle (and renders it instantly); like call activity, the main loop just polls it each tick (`tray::dismissed_ts`) and passes the start time to `step` as `dismissed` only if it matches `next_call` — so a stale dismissal (the call changed while the loop slept) can never mute a different call. Arming the item each tick (`tray_set_dismiss_target` with `next_call`'s start unix time; 0 disables it) also expires a stale dismissal
- Display: a positive countdown to an upcoming call (≤1h away), the negative minutes since it started, or "..." (dismissed-state rendering — the monochrome bell.slash SF Symbol — is owned by the tray, not `step`)
- Sleep: min of next alert instant, event start, start − 1h, and top-of-minute during a countdown; capped at 180s, floored at 1s
- `fire_alert` (side-effectful, called by main) sends the notification and speech (skipped when in a call)

### Calendar Integration (`src/ical.rs`)
- Single public type: `CalendarFeed` owns the URL and an internal cache of expanded occurrences; `feed.fetch(now)` refreshes the cache if expired (returning any error; stale data is kept on failure) and `feed.cal(now)` is the pure per-tick window selection returning `Cal { next_call }`
- Cache TTL is dynamic: 60s when `next_call` is within 10 minutes (catches last-minute moves/cancellations), 180s otherwise
- `Cal.next_call` = earliest upcoming event or one started <10 min ago (drives countdown, status and alerts)
- Expands recurring events (RRULE) via the `rrule` crate, honouring EXDATE, override instances (RECURRENCE-ID) and STATUS:CANCELLED
- Extracts video links from URL, LOCATION, or DESCRIPTION fields (Zoom, Google Meet, Microsoft Teams)

### Notifications (`src/notifications.rs` + `src/native/notifications.m`)
macOS UserNotifications framework integration in Objective-C:
- `NCNotificationDelegate` handles notification interactions; clicks (including the "Join" button) open the video link via `NSWorkspace`
- Uses "Blow.aiff" system sound with active interruption level
- Each send first clears previously delivered notifications, so unanswered alerts never pile up — only the newest is visible
- Requires notification permissions on first run, and only works from a signed `.app` bundle with a `CFBundleIdentifier`

### Call Activity Detection (`src/activity.rs` + `src/native/camera.m` + `src/native/microphone.m`)
`activity::in_call()` is true if the camera or the microphone is in use, so audio-only calls count too:
- Camera: CoreMediaIO — enumerates CMIO devices and checks `kCMIODevicePropertyDeviceIsRunningSomewhere` on each
- Microphone: CoreAudio — on macOS 14.2+ checks `kAudioProcessPropertyIsRunningInput` per process (excluding ourselves); older versions fall back to `kAudioDevicePropertyDeviceIsRunningSomewhere` on input-capable devices, which also trips on output-only use of combined devices like AirPods
- Any capture counts (e.g. dictation apps), not just call apps
- Prevents nags and speech from interrupting a call the user has already joined

### Text-to-Speech (`src/say.rs` + `src/phonon.rs`)
`tts_friendly` rewrites calendar shorthand in the spoken summary so TTS pronounces it sensibly ("1:1" → "1 to 1", "<>" / name slashes → "and", "w/" → "with", "|" → a pause) and respells names TTS voices mispronounce ("Logfire" → "log fire", "Pydantic" → "pie dantic"); notifications and the tray keep the literal title. Dual implementation:
- Gradium's Phonon 31m (default; `phonon.rs`, same model and default voice "Freya" as `sayn`): the q8 GGUF weights (65 MB) run on the pure-Rust `ptts` runtime, which reads raw text (no phonemizer) and normalises it itself. The checkpoint and voice are downloaded anonymously from pinned Hugging Face revisions (`gradium/phonon-31m-en`, `gradium/phonon-voices`) to `~/Library/Caches/nextcall/phonon/` by `phonon::prefetch` (spawned at startup, retried when an alert finds them missing), each checked against the SHA-256s in `src/checksums.txt`. Voice names resolve through the embedded catalog `src/voices.jsonl` (both copied from `sayn`). The model is loaded per utterance and dropped after; load plus synthesis of a typical alert takes ~0.3s. Samples play through `rodio`
- macOS built-in `say` command (system default voice): used when `say = true`, and as the fallback whenever Phonon fails — before the model has finished downloading, or for an unknown voice name
- Both paths block until playback ends, polling `activity::in_call()` every 500ms and cutting the announcement short as soon as it becomes active — so a long title never talks over the call the user just joined
- Speech is skipped, or cut short by the same poll, while the system is asleep (`power::asleep()`) — macOS runs the process during dark wakes (Power Nap) with the lid closed, which would otherwise announce calls to an empty room or leave playback paused to resume hours later

### System Sleep (`src/power.rs` + `src/native/power.m`)
`power::asleep()` is an atomic flag set by `NSWorkspaceWillSleepNotification` and cleared by `NSWorkspaceDidWakeNotification`. DidWake is only posted on a full user wake, so the flag stays set through dark wakes. `power::start()` registers the observers at startup; they're delivered via the main run loop (`tray::run`)

### Tray Icon (`src/tray.rs` + `src/native/tray.m`)
An AppKit `NSStatusItem` whose title is the countdown text — the only images are template glyphs: the stopwatch-lens logo while idle (the "..." title, loaded from `tray-icon.png` in Resources), the SF Symbol bell while dismissed, and a warning triangle while calendar fetches fail (armed via `tray_set_warning` each fetch cycle, self-clearing on recovery; fetch errors go to the log, not a notification). A single `render()` derives the display (title, bell icon, Dismiss/Revert item title) from the last title and the dismiss toggle, which the tray owns; `tray_set_dismiss_target`/`tray_dismissed_ts` are the atomics Rust arms/polls each tick. `tray_set_title`/`tray_set_status`/`tray_set_log_path` are thread-safe (dispatch to the main queue); `tray_run` runs the `NSApplication` event loop on the main thread and never returns. The menu's "Check audio" item is the one path from ObjC back into Rust: `tray_set_check_audio` registers a C function pointer (`main::check_audio`) that the tray runs on a background queue; it speaks a test phrase naming the engine ("…using the Phonon model with the Freya voice", or the `say` fallback) via `say::say` and logs/notifies on failure.

### Build Configuration (`build.rs`)
Compiles `src/native/*.m` with the `cc` crate (ARC enabled) and links the required frameworks: Foundation, AppKit, UserNotifications, CoreMediaIO, CoreAudio. Every `.m` file must be listed explicitly in `build.rs`. TTS is pure Rust (`ptts`), so nothing extra goes in the `.app`.

### Icons (`assets/`)
`logo.svg` is the monotone stopwatch-lens logo (black); `logo-white.svg` is the same glyph in white, used as the README's dark-mode `<picture>` source; `appicon.svg` is the glyph in white on a dark plate. `assets/make-icons.sh` regenerates the checked-in artifacts (`AppIcon.icns`, `tray-icon.png`) with `sips` + `iconutil` — rerun it whenever the SVGs change. `build.sh` copies the artifacts into `Contents/Resources`.

## Platform-Specific Notes

- **macOS only**: This application uses macOS-specific frameworks (UserNotifications, CoreMediaIO, CoreAudio)
- Requires macOS notification permissions to function properly
- Uses native `say` command for text-to-speech fallback (and when `say = true`)
- Edition 2024 is specified in Cargo.toml (note: this may require a recent Rust version)

## Development Patterns

- OS interaction lives in Objective-C (`src/native/*.m`); Rust calls it through a small C API (`unsafe extern "C"` declarations in the wrapper modules). Keep the boundary C-only: no ObjC types, no Rust types, just UTF-8 strings and scalars
- Error handling uses `anyhow::Result` for application errors
- Custom error enum (`CalendarError`) for iCal-specific errors
