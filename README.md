<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-white.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo.svg">
    <img alt="Nextcall logo" src="assets/logo.svg" width="140">
  </picture>
</div>

# Nextcall

A macOS menu bar app that makes sure you're never late to a video call.

Nextcall watches your calendar's iCal feed and shows your next call and a countdown to it in the menu bar.
Its menu lists the rest of today's calls; click one to join it.

When a call starts it notifies you with a system notification and a spoken announcement.

It can also transcribe and summarise your calls, and push the notes to a git repo. See
[Call transcripts](#call-transcripts).

## Install

```bash
git clone https://github.com/samuelcolvin/nextcall
cd nextcall
make install          # builds Nextcall.app and copies it to /Applications
open /Applications/Nextcall.app
```

Requires macOS 12+ and a Rust toolchain to build. macOS only delivers notifications from a signed `.app`
bundle, so the build signs it; grant the permission on first run.

If you want call transcripts, run `make signing-cert` once before `make install`.
It creates a local certificate to sign with, so that macOS remembers the app's permissions when you rebuild it.

## Configuration

Create `~/nextcall.toml` (the current working directory is also checked):

```toml
# Secret address of your calendar in iCal format, e.g. from Google Calendar:
# Settings > your calendar > Integrate calendar > Secret address in iCal format
ical_url = "https://calendar.google.com/calendar/ical/.../basic.ics"

# Optional: voice for spoken announcements. They use Gradium's local Phonon 31m
# model (downloaded once, ~65 MB, to ~/Library/Caches/nextcall/), and the macOS
# `say` command until it's ready or if it fails. Any voice from Gradium's
# catalog works, e.g. Freya (default, young British), Bryony, Zoey; the full
# list, with descriptions, is in src/voices.jsonl.
voice = "Freya"

# Optional: always use the macOS `say` command instead
say = false

# Optional: your name in call transcripts, as call apps show it
my_name = "Priya Shah"

# Optional: transcribe calls. Leave this section out to turn the feature off.
[transcripts]
repo = "~/code/call-notes"   # an existing clone of a git repo
enabled = true               # until you use the switch in the menu
keep_audio_days = 7          # audio is deleted this long after its call
language = "en"              # or ar, de, el, es, fr, it, ja, ko, nl, pl, pt, vi, zh, auto

# Optional: Gemini, for summaries and for short titles in the menu bar. Without a
# key, calls are still transcribed and pushed. Compare models at pydantic.dev/models
[gemini]
model = "gemini-4-argon"         # writes summaries; Gemini 3 or later
title_model = "gemini-3.8-flash" # shortens titles for the menu bar
api_key = "..."                  # or the GEMINI_API_KEY environment variable
# vertex_project = "..."         # instead of a key: Vertex, with your `gcloud` login
# vertex_location = "global"
```

## Call transcripts

With a `[transcripts]` section, Nextcall records every call it notices in Zoom, Google Meet, Slack huddles and
Microsoft Teams, scheduled or not.
Meet and Teams calls are noticed in Chrome and other Chromium browsers.
The menu bar icon is a microphone while it records.

After the call it writes a Markdown file to your repo, such as `2026-12/2026-12-22-1000-weekly-sync.md`, then commits
that file and pushes. The file has the call's details as frontmatter, a summary by topic with decisions and action
items, and the transcript with the speakers' names.

- **Switching it off:** untick "Transcribe next call" in the menu, which stays off until you tick it again. During a
  call it reads "Transcribe this call": unticking it stops that call only and deletes what was recorded.
- **What leaves your Mac:** the notes and the glossary, to your git remote. With Gemini, also the transcript, the
  glossary, the title and the names of people invited or on the call. Titles over 15 characters are sent to be shortened. Audio never leaves your Mac.
- **Consent:** Nextcall doesn't tell the other people that they are recorded. In many places you have to.
- **Glossary:** `glossary.txt` in your repo lists names the speech model misspells, such as products and companies,
  one per line. After each call Gemini adds the names that call's transcript got wrong, and later calls are transcribed
  with those names favoured. You can edit the file yourself. Without Gemini it only has what you put in it.
- **The repo:** use one kept for these notes. Nextcall commits to whichever branch is checked out and pushes that whole
  branch, so commits of your own on it are pushed too, and rebased if the remote has moved on.
- **Disk space:** audio takes about 230 MB per hour of call, and the speech models 730 MB.

It needs macOS 14.4 or later on Apple silicon, and three permissions, which macOS asks for on first run:

- **Microphone**, for your side of the call.
- **System Audio Recording**, for the other side.
- **Accessibility**, to read the names of who is speaking from the call app's window. Without it, calls in a browser are
  only noticed if they are in your calendar, and speakers are named only in one-to-one calls or by Gemini.

### Who said what

Your side is known, because the microphone is recorded separately. Voices on the other side are told apart by a local
model, then matched to the names the call app marks as speaking.
A voice that can't be matched is called "Unknown 1" and so on, and Gemini is asked who it is.
It can pick someone invited, or use a name said in the call, as when someone introduces themself; that name is spelled
as it was heard, which can be wrong.
Names it finds are listed under `inferred_speakers` in the file.

Call apps change their windows without notice, which can stop names from working. If Google Meet does, find the new CSS
class of the speaking person's tile and add it to the config:

```toml
[speakers]
meet_speaking_classes = ["v5h6Xc"]
```

Recordings are in `~/Library/Application Support/nextcall/recordings/`. To process one again and print the result
without saving it, run `/Applications/Nextcall.app/Contents/MacOS/nextcall process <folder>`.

## Credits

- Speech to text: [Cohere Transcribe 2 Nano](https://huggingface.co/FluidInference/cohere-transcribe-2.0-nano-coreml)
  (Apache 2.0), converted to Core ML by FluidInference. The code that runs it is a port of
  [FluidAudio](https://github.com/FluidInference/FluidAudio) (Apache 2.0).
- Telling voices apart: [speakrs](https://crates.io/crates/speakrs) and its
  [models](https://huggingface.co/avencera/speakrs-models) (CC BY 4.0), used unmodified.
- The rules for reading speakers from call windows are adapted from these MIT-licensed projects:
  [Yogurt](https://github.com/FrigadeHQ/yogurt) (© 2026 Frigade),
  [Deino](https://github.com/xenshreyas/Deino) (© 2026 Shreyas Goyal),
  [stenly](https://github.com/wbunting/stenly) (© 2026 William Bunting) and
  [Pipit](https://github.com/Neeeser/Pipit) (© 2026 Pipit contributors).
