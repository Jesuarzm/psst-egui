# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.0] - 2026-12-20

### Added
- More lyrics sources besides Spotify and LRCLIB: LyricsPlus, Better Lyrics, KuGou, YouTube Music and Unison. Several time every word. They are asked in parallel and the first in priority order that has the song wins, in 5 seconds at most. Results for another recording (live takes, covers, the sung version of an instrumental, a different length) are skipped. A source that fails three times in a row is paused for 5 minutes, and for longer each time (up to an hour) if it still fails afterwards; one that answers "too many requests" is paused for as long as it asks. Only temporary errors are retried.
- Settings → Lyrics and translation → Lyrics sources: a switch for each source, and their priority, changed by holding one and dragging it. "Reset order" goes back to the default. Saved lyrics from a source that is turned off are replaced when another one has the song.
- The LyricsPlus server can be changed there too, in case the public one is down.
- "Prefer lyrics timed by word" (Settings → Lyrics and translation, on by default): lyrics timed only by line are shown right away, and the other sources are asked for up to 3 seconds for a version of the same recording with word times. It also applies, once, to lyrics already saved.
- "Try another source" in the lyrics view replaces the lyrics with the next source's, and remembers it.
- Translations and pronunciation that come with the lyrics (KuGou, Unison, Better Lyrics or LyricsPlus, for some songs) are used before DeepL or LibreTranslate, without spending quota, if they cover at least half of the lines. This also brings pronunciation to scripts other than Japanese and Chinese. The lyrics view says where the translation and the pronunciation come from.
- "Context lines" (Settings → Lyrics and translation): how many lines are shown on each side of the current one. By default, 1 when the translation or the pronunciation is shown.
- "No connection — reconnecting…" banner over the main view when the connection is lost, and "Connected" for a moment when it is back. Without a connection the lyrics sources are not asked; the lyrics load by themselves when it returns.
- The source under the lyrics title links to its project; lyrics from Unison also credit, with a link, the person who submitted them.
- Log file for diagnosing problems: `~/.cache/psst-tui/psst.log` (plus the previous one, about 5 MB in total). It records connections, API errors, rate limits, and player and audio device events; never titles, lyrics, IDs or account data.
- When the playback stops because of the audio device or of tracks that can't be played, the bottom bar and Now Playing say so.
- `PSST_NO_RESUME=1` starts without restoring the queue or opening a playlist, for testing.

### Changed
- "Loading", "no lyrics", "instrumental" and errors are shown in the style of the lyrics, with what each source said, in a few words, under "Details".
- Instrumental breaks take less room: a small ♪, and only one for several in a row.

### Fixed
- A translation that arrived after switching to another source's lyrics could show for a moment under the wrong lines.
- Playback stopping by itself, with the buttons doing nothing until a restart. Several causes:
  - After suspending the computer, expired logins were still taken as valid, every track failed to load, and after three failures the player emptied its queue. Expiry now follows the real clock, a temporary failure is retried until the connection is back, and the queue is kept.
  - A connection that died silently left requests waiting forever. They now have a time limit, after which the session reconnects with the saved login.
  - A piece of a song that failed to download was never asked for again. The download now goes on from the last byte received, and so does the song.
  - An audio device that stopped (headset turned off, sound server restarted) was never reopened, and could block the whole player. It is now reopened on the current default device and the song goes on from the same position.
  - Pausing while a track was loading left the player in an invalid state.
- Tracks shown as `spotify:track:…`, without artist or cover: opening a long playlist for the first time went over the request limit, and the failed tracks were never asked for again. They now show "loading…" and arrive in the background, with what is playing and the rest of the queue first.
- Opening a playlist without a connection no longer freezes the window, and opening it again retries.
- The next track is really loaded in advance (the current one was being loaded again instead), so there is less silence between songs.
- The cover of the previous song stayed while the new one couldn't be loaded. A placeholder is shown instead, and the next song's cover is downloaded ahead.
- A second "♪" under instrumental breaks, as if it were their translation. Lines without letters, or whose translation says the same, no longer show a translation or pronunciation, nor are they sent to be translated.
- Every streamed song left a temporary file and a thread behind until the app was closed.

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

[0.5.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/Jesuarzm/psst-egui/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/Jesuarzm/psst-egui/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Jesuarzm/psst-egui/releases/tag/v0.2.0
