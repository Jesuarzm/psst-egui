# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - 2026-12-06

### Added
- LRCLIB as a lyrics fallback when Spotify has none (synced, plain or instrumental); the source is shown under the title.
- Plain (unsynced) lyrics are shown when no timing is available.
- LibreTranslate as a second translation provider, with optional fallback when the primary provider's quota runs out.
- On-demand translation mode (default): changing songs only shows translations that are already saved, so no quota is spent while browsing; 🌐 Translate fetches the rest.
- Per-line translation cache shared across songs.
- Fast / Animated UI mode: smooth lyric scrolling, panel and notification fades and a cover crossfade (short ease-out transitions), or minimal repaints. In Animated mode the lyric line change starts just ahead of the new line, so it has settled when the voice comes in; seeking jumps straight to the new line.
- `PSST_DEBUG_FPS=1` prints the frame rate and frame times to stderr.
- Karaoke-style highlight of the word being sung on the current lyric line: a smooth sweep in Animated mode, whole words in Fast mode. Uses word timing from the source (enhanced LRC word marks, Spotify syllable sync) and estimates it from the line timing otherwise, with CJK handled per character. Can be turned off in Settings → Lyrics and translation.
- Interface language setting (English / Spanish) via rust-i18n, following the system locale by default and applied without a restart.

### Changed
- Settings is now a full page with a section list (Interface, Account, Lyrics and translation, Spotify search, Cache) instead of a fixed floating window; Esc or "← Back" closes it.
- Lyrics load in a background thread and are cached on disk.
- Album covers are downloaded and decoded off the UI thread, so changing songs no longer freezes the window for a moment.
- Lyrics already in the target language are not sent for translation, and empty and duplicate lines are skipped.
- Logs and console messages are in English.
- The lyrics follow the playback position between the player's once-a-second reports, so line changes land on time.

### Fixed
- Temporary network errors no longer show up as "no lyrics": lyrics are retried automatically and a Retry button is offered.

## [0.2.0] - 2026-11-17

### Added
- Initial public release.

[0.3.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Jesuarzm/psst-egui/releases/tag/v0.2.0
