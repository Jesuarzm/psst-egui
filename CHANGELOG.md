# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-07

### Added
- Playlist sidebar order, chosen from the ⇅ menu in its header: Spotify (library order), Recent (last played first; the default) or Custom. Custom is arranged by holding a playlist with the left button until it lifts, then dragging it (Esc cancels); new playlists go at the end, and "Reset order" goes back to the library order. Dragging in another mode switches to Custom starting from the current order. The order is kept locally, since Spotify doesn't allow reordering the library.
- Compact sidebar (« button or Ctrl+B): covers only, with the name in a tooltip; the width change is animated in Animated mode.
- Liked Songs has its own cover, drawn by the app in the theme's accent color.
- Narrow windows (common with tiling compositors such as Hyprland): the playlist sidebar switches to compact on its own, and when Now Playing still doesn't fit as a side panel it opens over the main view, with a dimmed backdrop, instead of disappearing. Esc or a click outside closes it.
- A "Playlists" button in the lyrics view opens the playlist sidebar over the lyrics; double-clicking a playlist plays it and closes the overlay.
- Create, edit and delete playlists (Web API): "+" in the sidebar header creates one (name and description; Spotify makes playlists created by development-mode apps public); right-clicking one of your playlists edits its name, description and cover (a local JPEG or PNG, cropped and resized to fit Spotify's 256 KB limit), or deletes it after a confirmation. Playlists of other users get "Remove from library" instead. The sidebar and its cache update without restarting.
- "Remove from this playlist" in the track context menu of your own playlists, and the track context menu (like, "Add to playlist") on search results and on artist and album pages too.
- Settings → About: version and build commit (hidden when built without git), links to the repository, releases and issue tracker, MIT license and credit to psst, a button that copies version, commit, session (Wayland/X11) and UI scale for bug reports, and "Check for updates", which asks GitHub for the latest release only when pressed.
- Clear messages for Web API errors 401 (login rejected), 403 (not allowed, or a missing permission) and 429 (too many requests).

### Changed
- Shuffle remembers what you heard: per playlist (and Liked Songs), tracks played for 30 seconds (or half of a shorter track) go to the end of the next shuffle, oldest first, so a playlist is heard in full before anything repeats; then the cycle starts over. Tracks by the same artist are kept apart where possible, also in search, artist and album queues. Playing a playlist in Random starts with a track not heard yet; a double-clicked track still plays first. The history lives in `~/.cache/psst-tui/shuffle-history.json`.
- Opening Now Playing no longer raises the minimum window size.
- README: step-by-step guide to creating your own Spotify app and Client ID for the Web API.
- The Web API login asks for the `ugc-image-upload` permission (custom playlist covers) and remembers the permissions granted; Settings asks to reconnect when they are missing.

## [0.3.1] - 2026-12-07

### Changed
- Now Playing panel: the cover, title, artists and album stay in place and only the "Up next" queue scrolls. The cover takes at most 40% of the panel height; when it can't be square it keeps the full width and shows the middle of the image.
- Release packages are built from the git tag in a clean chroot (`packaging/arch/build-release.sh`, using devtools), and the build no longer needs a `.git` directory.
- Arch package dependencies: added `hicolor-icon-theme` and `libglvnd` (instead of `mesa`, so any OpenGL driver works); dropped `zlib`, `zstd` and `brotli`, which the binary doesn't use.

### Fixed
- Wrapped lyric lines are centered row by row in Animated mode (including translation and pronunciation), and the word-by-word highlight follows each row.
- Playlists with an empty name show "Untitled playlist" instead of a blank entry.
- The artist line in queue and search rows was cut off at the bottom.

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

[0.4.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/Jesuarzm/psst-egui/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Jesuarzm/psst-egui/releases/tag/v0.2.0
