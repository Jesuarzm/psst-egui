pub mod file;
pub mod item;
pub mod queue;
pub mod shuffle;
mod storage;
mod worker;

use std::{
    mem,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
    thread,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};

use crate::{
    audio::output::{AudioOutput, AudioSink, DefaultAudioOutput, DefaultAudioSink},
    cache::CacheHandle,
    cdn::CdnHandle,
    error::Error,
    session::SessionService,
};

use self::{
    file::MediaPath,
    item::{LoadedPlaybackItem, PlaybackItem},
    queue::{Queue, QueueBehavior},
    worker::PlaybackManager,
};

const PREVIOUS_TRACK_THRESHOLD: Duration = Duration::from_secs(3);
const STOP_AFTER_CONSECUTIVE_LOADING_FAILURES: usize = 3;
/// A server that keeps refusing a track (HTTP 4xx) is not a network problem.
const MAX_REFUSALS: u32 = 4;

#[cfg(not(test))]
mod timing {
    use std::time::Duration;
    /// How often the player looks at itself while something should be happening.
    pub const TICK: Duration = Duration::from_millis(500);
    /// A load that takes longer than this is shown as a connection problem.
    pub const SLOW_LOAD: Duration = Duration::from_secs(5);
    /// Same for a playback position that does not advance.  Longer than the audio output needs to
    /// notice that the device is dead.
    pub const STALL: Duration = Duration::from_secs(5);
    pub const FIRST_RETRY: Duration = Duration::from_secs(1);
    pub const MAX_RETRY: Duration = Duration::from_secs(10);
    pub const PRELOAD_RETRY: Duration = Duration::from_secs(8);
}
#[cfg(test)]
mod timing {
    use std::time::Duration;
    pub const TICK: Duration = Duration::from_millis(10);
    pub const SLOW_LOAD: Duration = Duration::from_millis(300);
    pub const STALL: Duration = Duration::from_millis(1500);
    pub const FIRST_RETRY: Duration = Duration::from_millis(20);
    pub const MAX_RETRY: Duration = Duration::from_millis(80);
    pub const PRELOAD_RETRY: Duration = Duration::from_millis(50);
}

fn retry_delay(attempt: u32) -> Duration {
    (timing::FIRST_RETRY * 2_u32.pow(attempt.saturating_sub(1).min(8))).min(timing::MAX_RETRY)
}

/// Why the playback is interrupted.  The player is working on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// No network, or the session is being opened again.
    Connection,
    /// The audio device is being opened again.
    AudioOutput,
}

/// Loads an item ready to play from a position; runs in its own thread.
type Loader =
    dyn Fn(PlaybackItem, Duration, &PlaybackConfig) -> Result<LoadedPlaybackItem, Error> + Send + Sync;

#[derive(Clone)]
pub struct PlaybackConfig {
    pub bitrate: usize,
    pub pregain: f32,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            bitrate: 320,
            pregain: 3.0,
        }
    }
}

pub struct Player {
    state: PlayerState,
    preload: PreloadState,
    loader: Arc<Loader>,
    config: PlaybackConfig,
    queue: Queue,
    sender: Sender<PlayerEvent>,
    receiver: Receiver<PlayerEvent>,
    audio_output_sink: DefaultAudioSink,
    playback_mgr: PlaybackManager,
    consecutive_loading_failures: usize,
    /// Failed attempts to load the current item for a temporary reason.
    load_attempts: u32,
    trouble: Option<Trouble>,
    /// When the playback position last advanced.
    last_progress: Instant,
    preload_failed: Option<(PlaybackItem, Instant)>,
}

impl Player {
    pub fn new(
        session: SessionService,
        cdn: CdnHandle,
        cache: CacheHandle,
        config: PlaybackConfig,
        audio_output: &DefaultAudioOutput,
    ) -> Self {
        let loader = move |item: PlaybackItem, start: Duration, config: &PlaybackConfig| {
            let mut loaded = item.load(&session, cdn.clone(), cache.clone(), config)?;
            if !start.is_zero() {
                loaded.start_at(start);
            }
            Ok(loaded)
        };
        Self::with_loader(Arc::new(loader), config, audio_output)
    }

    fn with_loader(loader: Arc<Loader>, config: PlaybackConfig, audio_output: &DefaultAudioOutput) -> Self {
        let (sender, receiver) = unbounded();
        Self {
            playback_mgr: PlaybackManager::new(audio_output.sink(), sender.clone()),
            loader,
            config,
            sender,
            receiver,
            audio_output_sink: audio_output.sink(),
            state: PlayerState::Stopped,
            preload: PreloadState::None,
            queue: Queue::new(),
            consecutive_loading_failures: 0,
            load_attempts: 0,
            trouble: None,
            last_progress: Instant::now(),
            preload_failed: None,
        }
    }

    /// The next event to `handle`.  While something should be happening, a `Tick` comes
    /// regularly, so the player notices when it is not.
    pub fn next_event(&self) -> Option<PlayerEvent> {
        let active = matches!(
            self.state,
            PlayerState::Loading { .. } | PlayerState::Waiting { .. } | PlayerState::Playing { .. }
        );
        if !active {
            return self.receiver.recv().ok();
        }
        match self.receiver.recv_timeout(timing::TICK) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => Some(PlayerEvent::Tick),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    pub fn sender(&self) -> Sender<PlayerEvent> {
        self.sender.clone()
    }

    pub fn receiver(&self) -> Receiver<PlayerEvent> {
        self.receiver.clone()
    }

    pub fn handle(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::Command(cmd) => {
                self.handle_command(cmd);
                self.tick();
            }
            PlayerEvent::Loaded { item, result } => self.handle_loaded(item, result),
            PlayerEvent::Preloaded { item, result } => self.handle_preloaded(item, result),
            PlayerEvent::Position { position, path } => self.handle_position(position, path),
            PlayerEvent::EndOfTrack => self.handle_end_of_track(),
            PlayerEvent::Tick => self.tick(),
            PlayerEvent::Loading { .. }
            | PlayerEvent::Playing { .. }
            | PlayerEvent::Pausing { .. }
            | PlayerEvent::Resuming { .. }
            | PlayerEvent::Stopped
            | PlayerEvent::Waiting { .. }
            | PlayerEvent::Halted { .. }
            | PlayerEvent::Trouble(_)
            | PlayerEvent::Blocked { .. } => {}
        };
    }

    fn handle_command(&mut self, cmd: PlayerCommand) {
        if matches!(
            cmd,
            PlayerCommand::LoadQueue { .. }
                | PlayerCommand::LoadAndPlay { .. }
                | PlayerCommand::Previous
                | PlayerCommand::Next
                | PlayerCommand::SkipAhead { .. }
        ) {
            // the user chose something: start counting again
            self.consecutive_loading_failures = 0;
            self.load_attempts = 0;
        }
        match cmd {
            PlayerCommand::LoadQueue { items, position } => self.load_queue(items, position),
            PlayerCommand::LoadAndPlay { item } => self.load_and_play(item),
            PlayerCommand::Preload { item } => self.preload(item),
            PlayerCommand::Pause => self.pause(),
            PlayerCommand::Resume => self.resume(),
            PlayerCommand::PauseOrResume => self.pause_or_resume(),
            PlayerCommand::Previous => self.previous(),
            PlayerCommand::Next => self.next(),
            PlayerCommand::SkipAhead { count } => self.skip_ahead(count),
            PlayerCommand::Stop => self.stop(),
            PlayerCommand::Seek { position } => self.seek(position),
            PlayerCommand::Configure { config } => self.configure(config),
            PlayerCommand::SetQueueBehavior { behavior } => self.queue.set_behaviour(behavior),
            PlayerCommand::SetShuffleHints { hints, free_start } => self.queue.set_shuffle_hints(hints, free_start),
            PlayerCommand::AddToQueue { item } => self.queue.add(item),
            PlayerCommand::SetVolume { volume } => self.set_volume(volume),
        }
    }

    fn handle_loaded(&mut self, item: PlaybackItem, result: Result<LoadedPlaybackItem, Error>) {
        let (start, paused) = match self.state {
            PlayerState::Loading {
                item: requested_item,
                start,
                paused,
                ..
            } if item == requested_item => (start, paused),
            _ => {
                log::info!("stale load result received, ignoring");
                return;
            }
        };
        match result {
            Ok(loaded_item) => {
                self.consecutive_loading_failures = 0;
                self.load_attempts = 0;
                self.play_loaded(loaded_item, start, paused);
            }
            Err(err) => self.handle_loading_failure(item, start, paused, err),
        }
    }

    fn handle_loading_failure(&mut self, item: PlaybackItem, start: Duration, paused: bool, err: Error) {
        let refused = matches!(err.http_status(), Some(400..=499));
        if err.is_temporary() && !(refused && self.load_attempts >= MAX_REFUSALS) {
            // Skipping would not help: the next track would fail as well.
            self.load_attempts += 1;
            let delay = retry_delay(self.load_attempts);
            log::warn!(
                "could not load the track (attempt {}): {err}; trying again in {delay:.0?}",
                self.load_attempts
            );
            self.state = PlayerState::Waiting {
                item,
                start,
                paused,
                retry_at: Instant::now() + delay,
            };
            self.sender.send(PlayerEvent::Waiting { item, paused }).unwrap();
            self.set_trouble(Some(Trouble::Connection));
            return;
        }
        self.load_attempts = 0;
        self.consecutive_loading_failures += 1;
        if self.consecutive_loading_failures < STOP_AFTER_CONSECUTIVE_LOADING_FAILURES {
            log::error!("skipping, error while loading: {err}");
            self.next();
        } else {
            // The queue stays, so play, next and previous still work.
            log::error!("stopping, error while loading: {err}");
            self.consecutive_loading_failures = 0;
            self.state = PlayerState::Halted { item, start };
            self.set_trouble(None);
            self.sender.send(PlayerEvent::Halted { item }).unwrap();
        }
    }

    fn set_trouble(&mut self, trouble: Option<Trouble>) {
        if self.trouble != trouble {
            match trouble {
                Some(trouble) => log::warn!("playback interrupted: {trouble:?}"),
                None => log::info!("playback back to normal"),
            }
            self.trouble = trouble;
            self.sender.send(PlayerEvent::Trouble(trouble)).unwrap();
        }
    }

    /// Looks for anything that should be happening and is not.
    fn tick(&mut self) {
        match self.state {
            PlayerState::Waiting {
                item,
                start,
                paused,
                retry_at,
            } => {
                if Instant::now() >= retry_at {
                    self.load_and_play_from(item, start, paused);
                }
            }
            PlayerState::Loading { since, .. } => {
                if since.elapsed() >= timing::SLOW_LOAD {
                    self.set_trouble(Some(Trouble::Connection));
                }
            }
            PlayerState::Playing { position, .. } => {
                if self.playback_mgr.format_changed() {
                    self.reload(position, false);
                } else if self.audio_output_sink.is_broken() {
                    self.last_progress = Instant::now();
                    self.set_trouble(Some(Trouble::AudioOutput));
                } else if self.last_progress.elapsed() >= timing::STALL {
                    self.set_trouble(Some(Trouble::Connection));
                } else if self.trouble == Some(Trouble::AudioOutput) {
                    self.set_trouble(None);
                }
            }
            PlayerState::Paused { .. } | PlayerState::Halted { .. } | PlayerState::Stopped => {
                self.set_trouble(None);
            }
        }
    }

    /// Load the current track again, from `position`.
    fn reload(&mut self, position: Duration, paused: bool) {
        if let Some(&item) = self.queue.get_current() {
            log::info!("loading the track again at {position:.0?}");
            self.preload = PreloadState::None;
            self.load_and_play_from(item, position, paused);
        }
    }

    fn handle_preloaded(&mut self, item: PlaybackItem, result: Result<LoadedPlaybackItem, Error>) {
        match self.preload {
            PreloadState::Preloading {
                item: requested_item,
                ..
            } if item == requested_item => match result {
                Ok(loaded_item) => {
                    log::info!("preloaded audio file");
                    self.preload = PreloadState::Preloaded { item, loaded_item };
                }
                Err(err) => {
                    log::warn!("failed to preload audio file, error while opening: {err}");
                    self.preload = PreloadState::None;
                    self.preload_failed = Some((item, Instant::now()));
                }
            },
            _ => {
                log::info!("stale preload result received, ignoring");

                // We are not preloading this item, but because we sometimes extract the
                // preloading thread and use it for loading, let's check if the item is not
                // being loaded now.
                self.handle_loaded(item, result);
            }
        }
    }

    fn handle_position(&mut self, new_position: Duration, path: MediaPath) {
        match &mut self.state {
            PlayerState::Playing { position, .. } | PlayerState::Paused { position, .. } => {
                if *position != new_position {
                    *position = new_position;
                    self.last_progress = Instant::now();
                    if self.trouble == Some(Trouble::Connection) {
                        self.set_trouble(None);
                    }
                }
            }
            _ => {
                log::debug!("received unexpected position report");
            }
        }
        const PRELOAD_BEFORE_END_OF_TRACK: Duration = Duration::from_secs(30);
        let time_until_end_of_track = path.duration.checked_sub(new_position).unwrap_or_default();
        if time_until_end_of_track <= PRELOAD_BEFORE_END_OF_TRACK {
            if let Some(&item_to_preload) = self.queue.get_following() {
                self.preload(item_to_preload);
            }
        }
    }

    fn handle_end_of_track(&mut self) {
        self.queue.skip_to_following();
        if let Some(&item) = self.queue.get_current() {
            self.load_and_play(item);
        } else {
            self.stop();
        }
    }

    fn load_queue(&mut self, items: Vec<PlaybackItem>, position: usize) {
        self.queue.fill(items, position);
        if let Some(&item) = self.queue.get_current() {
            self.load_and_play(item);
        } else {
            self.stop();
        }
    }

    fn load_and_play(&mut self, item: PlaybackItem) {
        self.load_and_play_from(item, Duration::ZERO, false);
    }

    fn load_and_play_from(&mut self, item: PlaybackItem, start: Duration, paused: bool) {
        // Make sure to stop the sink, so any current audio source is cleared and the
        // playback stopped.
        self.audio_output_sink.stop();

        // Check if the item is already in the preloader state.
        let loading_handle = match mem::replace(&mut self.preload, PreloadState::None) {
            PreloadState::Preloaded {
                item: preloaded_item,
                loaded_item,
            } if preloaded_item == item && start.is_zero() => {
                // This item is already loaded in the preloader state.
                self.play_loaded(loaded_item, start, paused);
                return;
            }

            PreloadState::Preloading {
                item: preloaded_item,
                loading_handle,
            } if preloaded_item == item && start.is_zero() => {
                // This item is being preloaded. Take it out of the preloader state.
                loading_handle
            }

            preloading_other_file_or_none => {
                self.preload = preloading_other_file_or_none;
                // Item is not preloaded yet, load it in a background thread.
                self.spawn_loader("audio-load", item, start, |item, result| {
                    PlayerEvent::Loaded { item, result }
                })
            }
        };

        self.sender.send(PlayerEvent::Loading { item }).unwrap();
        self.state = PlayerState::Loading {
            item,
            start,
            paused,
            since: Instant::now(),
            _loading_handle: loading_handle,
        };
    }

    fn spawn_loader(
        &self,
        name: &str,
        item: PlaybackItem,
        start: Duration,
        event: fn(PlaybackItem, Result<LoadedPlaybackItem, Error>) -> PlayerEvent,
    ) -> JoinHandle<()> {
        let sender = self.sender.clone();
        let loader = self.loader.clone();
        let config = self.config.clone();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // without an answer the player would stay loading for ever
                let result = panic::catch_unwind(AssertUnwindSafe(|| loader(item, start, &config)))
                    .unwrap_or_else(|_| Err(Error::JoinError));
                let _ = sender.send(event(item, result));
            })
            .expect("could not spawn the audio loading thread")
    }

    fn preload(&mut self, item: PlaybackItem) {
        if self.is_in_preload(item)
            || matches!(self.preload_failed, Some((failed, at)) if failed == item && at.elapsed() < timing::PRELOAD_RETRY)
        {
            return;
        }
        let loading_handle = self.spawn_loader("audio-preload", item, Duration::ZERO, |item, result| {
            PlayerEvent::Preloaded { item, result }
        });
        self.preload = PreloadState::Preloading {
            item,
            loading_handle,
        };
    }

    fn set_volume(&mut self, volume: f64) {
        self.audio_output_sink.set_volume(volume as f32);
    }

    fn play_loaded(&mut self, loaded_item: LoadedPlaybackItem, position: Duration, paused: bool) {
        log::info!("{} a track at {position:.0?}", if paused { "loaded" } else { "playing" });
        let path = loaded_item.file.path();
        self.playback_mgr.load(loaded_item);
        self.last_progress = Instant::now();
        self.state = PlayerState::Playing { path, position };
        self.sender
            .send(PlayerEvent::Playing { path, position })
            .unwrap();
        if paused {
            self.pause();
        } else {
            self.audio_output_sink.resume();
        }
        self.set_trouble(None);
    }

    fn pause(&mut self) {
        match &mut self.state {
            PlayerState::Playing { path, position } | PlayerState::Paused { path, position } => {
                log::info!("pausing playback");
                let (path, position) = (*path, *position);
                self.audio_output_sink.pause();
                self.sender
                    .send(PlayerEvent::Pausing { path, position })
                    .unwrap();
                self.state = PlayerState::Paused { path, position };
            }
            PlayerState::Loading { item, paused, .. } | PlayerState::Waiting { item, paused, .. } => {
                log::info!("pausing as soon as the track is loaded");
                *paused = true;
                let item = *item;
                self.sender
                    .send(PlayerEvent::Waiting { item, paused: true })
                    .unwrap();
            }
            PlayerState::Halted { .. } | PlayerState::Stopped => {
                log::debug!("nothing to pause");
            }
        }
    }

    fn resume(&mut self) {
        match &mut self.state {
            PlayerState::Playing { path, position } | PlayerState::Paused { path, position } => {
                log::info!("resuming playback");
                let (path, position) = (*path, *position);
                if self.playback_mgr.format_changed() {
                    return self.reload(position, false);
                }
                self.audio_output_sink.resume();
                self.sender
                    .send(PlayerEvent::Resuming { path, position })
                    .unwrap();
                self.last_progress = Instant::now();
                self.state = PlayerState::Playing { path, position };
            }
            PlayerState::Loading { item, paused, .. } => {
                *paused = false;
                let item = *item;
                self.sender
                    .send(PlayerEvent::Waiting { item, paused: false })
                    .unwrap();
            }
            PlayerState::Waiting { item, start, .. } | PlayerState::Halted { item, start } => {
                // the user insists: try now
                let (item, start) = (*item, *start);
                self.load_attempts = 0;
                self.consecutive_loading_failures = 0;
                self.sender
                    .send(PlayerEvent::Waiting { item, paused: false })
                    .unwrap();
                self.load_and_play_from(item, start, false);
            }
            PlayerState::Stopped => {
                log::debug!("nothing to resume");
            }
        }
    }

    fn pause_or_resume(&mut self) {
        match &self.state {
            PlayerState::Playing { .. }
            | PlayerState::Loading { paused: false, .. }
            | PlayerState::Waiting { paused: false, .. } => self.pause(),
            PlayerState::Paused { .. }
            | PlayerState::Loading { paused: true, .. }
            | PlayerState::Waiting { paused: true, .. }
            | PlayerState::Halted { .. } => self.resume(),
            PlayerState::Stopped => {}
        }
    }

    fn previous(&mut self) {
        if self.is_near_playback_start() {
            self.queue.skip_to_previous();
            if let Some(&item) = self.queue.get_current() {
                self.load_and_play(item);
            } else {
                self.stop();
            }
        } else {
            self.seek(Duration::default());
        }
    }

    fn next(&mut self) {
        self.queue.skip_to_next();
        if let Some(&item) = self.queue.get_current() {
            self.load_and_play(item);
        } else {
            self.stop();
        }
    }

    fn skip_ahead(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        self.queue.skip_ahead(count);
        if let Some(&item) = self.queue.get_current() {
            self.load_and_play(item);
        } else {
            self.stop();
        }
    }

    /// Próximas pistas de la cola, en orden de reproducción.
    pub fn upcoming(&self, limit: usize) -> Vec<PlaybackItem> {
        self.queue.upcoming(limit)
    }

    fn stop(&mut self) {
        self.sender.send(PlayerEvent::Stopped).unwrap();
        self.audio_output_sink.stop();
        self.state = PlayerState::Stopped;
        self.queue.clear();
        self.consecutive_loading_failures = 0;
        self.load_attempts = 0;
        self.set_trouble(None);
    }

    fn seek(&mut self, position: Duration) {
        self.last_progress = Instant::now();
        self.playback_mgr.seek(position);
    }

    fn configure(&mut self, config: PlaybackConfig) {
        self.config = config;
    }

    fn is_near_playback_start(&self) -> bool {
        match self.state {
            PlayerState::Playing { position, .. } | PlayerState::Paused { position, .. } => {
                position < PREVIOUS_TRACK_THRESHOLD
            }
            // nothing sounds yet, so there is no start to go back to
            PlayerState::Loading { .. } | PlayerState::Waiting { .. } | PlayerState::Halted { .. } => true,
            PlayerState::Stopped => false,
        }
    }

    fn is_in_preload(&self, item: PlaybackItem) -> bool {
        match self.preload {
            PreloadState::Preloading { item: p_item, .. }
            | PreloadState::Preloaded { item: p_item, .. } => p_item == item,
            _ => false,
        }
    }
}

pub enum PlayerCommand {
    /// For the next `LoadQueue` with as many items: shuffle with memory (see `shuffle`).
    /// `free_start`: in Random, ignore the given position and start with an unheard track.
    SetShuffleHints {
        hints: Vec<shuffle::ShuffleHint>,
        free_start: bool,
    },
    LoadQueue {
        items: Vec<PlaybackItem>,
        position: usize,
    },
    LoadAndPlay {
        item: PlaybackItem,
    },
    Preload {
        item: PlaybackItem,
    },
    Pause,
    Resume,
    PauseOrResume,
    Previous,
    Next,
    /// salta `count` pistas hacia adelante en la cola (1 = `Next`).
    SkipAhead {
        count: usize,
    },
    Stop,
    Seek {
        position: Duration,
    },
    Configure {
        config: PlaybackConfig,
    },
    SetQueueBehavior {
        behavior: QueueBehavior,
    },
    AddToQueue {
        item: PlaybackItem,
    },
    /// Change playback volume to a value in 0.0..=1.0 range.
    SetVolume {
        volume: f64,
    },
}

pub enum PlayerEvent {
    Command(PlayerCommand),
    /// Track has started loading.  `Loaded` follows.
    Loading {
        item: PlaybackItem,
    },
    /// Track loading either succeeded or failed.  `Playing` follows in case of
    /// success.
    Loaded {
        item: PlaybackItem,
        result: Result<LoadedPlaybackItem, Error>,
    },
    /// Next item in queue has been either successfully preloaded or failed to
    /// preload.
    Preloaded {
        item: PlaybackItem,
        result: Result<LoadedPlaybackItem, Error>,
    },
    /// Player has started playing new track.  `Position` events will follow.
    Playing {
        path: MediaPath,
        position: Duration,
    },
    /// Player is in a paused state.  `Resuming` might follow.
    Pausing {
        path: MediaPath,
        position: Duration,
    },
    /// Player is resuming playback of a track.  `Position` events will follow.
    Resuming {
        path: MediaPath,
        position: Duration,
    },
    /// Position of the playback head has changed.
    Position {
        path: MediaPath,
        position: Duration,
    },
    /// Player would like to continue playing, but is blocked, waiting for I/O.
    Blocked {
        path: MediaPath,
        position: Duration,
    },
    /// Player has finished playing a track.  `Loading` or `Playing` might
    /// follow if the queue is not empty, `Stopped` will follow if it is.
    EndOfTrack,
    /// The queue is empty.
    Stopped,
    /// The track could not be loaded yet.  The player tries again by itself, and then plays
    /// it, or leaves it paused if `paused`.
    Waiting {
        item: PlaybackItem,
        paused: bool,
    },
    /// Several tracks in a row cannot be played.  The queue is kept, and play tries again.
    Halted {
        item: PlaybackItem,
    },
    /// The playback was interrupted, or (`None`) goes on.
    Trouble(Option<Trouble>),
    /// Nothing happened for a while; see `Player::next_event`.
    Tick,
}

enum PlayerState {
    Loading {
        item: PlaybackItem,
        start: Duration,
        /// Do not play it when it is ready.
        paused: bool,
        since: Instant,
        _loading_handle: JoinHandle<()>,
    },
    /// Loading failed for a temporary reason.
    Waiting {
        item: PlaybackItem,
        start: Duration,
        paused: bool,
        retry_at: Instant,
    },
    /// Loading failed for good, several times in a row.
    Halted {
        item: PlaybackItem,
        start: Duration,
    },
    Playing {
        path: MediaPath,
        position: Duration,
    },
    Paused {
        path: MediaPath,
        position: Duration,
    },
    Stopped,
}

enum PreloadState {
    Preloading {
        item: PlaybackItem,
        loading_handle: JoinHandle<()>,
    },
    Preloaded {
        item: PlaybackItem,
        loaded_item: LoadedPlaybackItem,
    },
    None,
}

#[cfg(all(test, feature = "cpal"))]
mod tests {
    use std::{
        collections::VecDeque,
        io::Cursor,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use parking_lot::Mutex;

    use super::{file::AudioFormat, *};
    use crate::{
        audio::{
            decode::{AudioCodecFormat, AudioDecoder},
            normalize::NormalizationLevel,
            output::cpal::{fake::*, CpalOutput},
        },
        item_id::{FileId, ItemId, ItemIdType},
        player::file::MediaFile,
    };

    const FRAME: Duration = Duration::from_micros(26_122);

    /// An MP3 with `frames` frames of silence.
    fn silence(frames: usize) -> Vec<u8> {
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        frame.repeat(frames)
    }

    fn items(n: usize) -> Vec<PlaybackItem> {
        (1..=n)
            .map(|i| PlaybackItem {
                item_id: ItemId::from_base16(&format!("{i:032x}"), ItemIdType::Track).unwrap(),
                norm_level: NormalizationLevel::None,
            })
            .collect()
    }

    /// The player with invented audio, a fake device, and a network that can be cut.
    struct Rig {
        device: FakeDevice,
        online: Arc<AtomicBool>,
        loads: Arc<AtomicUsize>,
        /// Errors for the next loads.
        errors: Arc<Mutex<VecDeque<Error>>>,
        starts: Arc<Mutex<Vec<Duration>>>,
        sender: Sender<PlayerEvent>,
        seen: Arc<Mutex<Seen>>,
    }

    #[derive(Default, Clone, Debug)]
    struct Seen {
        playing: Option<ItemId>,
        is_playing: bool,
        position: Duration,
        trouble: Option<Trouble>,
        waiting: usize,
        halted: bool,
        stopped: bool,
    }

    impl Rig {
        fn new() -> Self {
            let device = FakeDevice::new();
            let output = CpalOutput::open_with(device.clone()).unwrap();
            let online = Arc::new(AtomicBool::new(true));
            let loads = Arc::new(AtomicUsize::new(0));
            let errors: Arc<Mutex<VecDeque<Error>>> = Arc::default();
            let starts: Arc<Mutex<Vec<Duration>>> = Arc::default();
            let loader = {
                let (online, loads, errors, starts) = (online.clone(), loads.clone(), errors.clone(), starts.clone());
                move |item: PlaybackItem, start: Duration, _: &PlaybackConfig| {
                    loads.fetch_add(1, Ordering::SeqCst);
                    if !online.load(Ordering::SeqCst) {
                        return Err(Error::SessionDisconnected);
                    }
                    if let Some(err) = errors.lock().pop_front() {
                        return Err(err);
                    }
                    starts.lock().push(start);
                    let frames = 20_000;
                    let mut loaded = LoadedPlaybackItem {
                        file: MediaFile::local(MediaPath {
                            item_id: item.item_id,
                            file_id: FileId::default(),
                            file_format: AudioFormat::Mp3,
                            duration: FRAME * frames,
                        }),
                        source: AudioDecoder::new(Cursor::new(silence(frames as usize)), AudioCodecFormat::Mp3)?,
                        norm_factor: 1.0,
                        start: 0,
                    };
                    if !start.is_zero() {
                        loaded.start_at(start);
                    }
                    Ok(loaded)
                }
            };
            let mut player = Player::with_loader(Arc::new(loader), PlaybackConfig::default(), &output);
            let sender = player.sender();
            let seen: Arc<Mutex<Seen>> = Arc::default();
            thread::spawn({
                let seen = seen.clone();
                move || {
                    let _output = output;
                    while let Some(event) = player.next_event() {
                        {
                            let mut seen = seen.lock();
                            match &event {
                                PlayerEvent::Playing { path, position } | PlayerEvent::Resuming { path, position } => {
                                    seen.playing = Some(path.item_id);
                                    seen.is_playing = true;
                                    seen.position = *position;
                                    seen.halted = false;
                                }
                                PlayerEvent::Position { position, .. } => seen.position = *position,
                                PlayerEvent::Pausing { .. } => seen.is_playing = false,
                                PlayerEvent::Waiting { .. } => seen.waiting += 1,
                                PlayerEvent::Halted { .. } => seen.halted = true,
                                PlayerEvent::Trouble(trouble) => seen.trouble = *trouble,
                                PlayerEvent::Stopped => seen.stopped = true,
                                _ => {}
                            }
                        }
                        player.handle(event);
                    }
                }
            });
            Self { device, online, loads, errors, starts, sender, seen }
        }

        fn command(&self, command: PlayerCommand) {
            self.sender.send(PlayerEvent::Command(command)).unwrap();
        }

        fn play(&self, n: usize) -> Vec<PlaybackItem> {
            let items = items(n);
            self.command(PlayerCommand::LoadQueue { items: items.clone(), position: 0 });
            items
        }

        fn seen(&self) -> Seen {
            self.seen.lock().clone()
        }

        fn wait(&self, what: &str, condition: impl Fn(&Seen) -> bool) {
            wait_until(what, || condition(&self.seen()));
        }
    }

    #[test]
    fn waits_for_the_network_and_keeps_the_queue() {
        let rig = Rig::new();
        let items = rig.play(4);
        rig.wait("the first track", |s| s.playing == Some(items[0].item_id));

        rig.online.store(false, Ordering::SeqCst);
        rig.command(PlayerCommand::Next);
        rig.wait("it says so", |s| s.trouble == Some(Trouble::Connection));
        // many more failures than the three that used to clear the queue
        rig.wait("several attempts", |s| s.waiting >= 5);
        assert!(!rig.seen().stopped && !rig.seen().halted);

        rig.online.store(true, Ordering::SeqCst);
        rig.wait("the same track", |s| s.playing == Some(items[1].item_id) && s.trouble.is_none());
        rig.command(PlayerCommand::Next);
        rig.wait("next still works", |s| s.playing == Some(items[2].item_id));
    }

    #[test]
    fn the_buttons_work_while_waiting() {
        let rig = Rig::new();
        rig.online.store(false, Ordering::SeqCst);
        let items = rig.play(3);
        rig.wait("an attempt", |s| s.waiting >= 2);
        rig.command(PlayerCommand::Next);
        rig.command(PlayerCommand::PauseOrResume);
        thread::sleep(Duration::from_millis(50));
        rig.online.store(true, Ordering::SeqCst);
        // paused while there was no network: it loads but does not start to sound
        rig.wait("it loads", |s| s.playing == Some(items[1].item_id) && !s.is_playing);
        rig.command(PlayerCommand::PauseOrResume);
        rig.wait("it plays", |s| s.is_playing && s.position > Duration::ZERO);
    }

    /// `Pause` before the track was ready used to leave the player in an invalid state.
    #[test]
    fn pausing_while_loading() {
        let rig = Rig::new();
        rig.play(1);
        rig.command(PlayerCommand::Pause);
        rig.wait("it loads paused", |s| s.playing.is_some() && !s.is_playing);
        rig.command(PlayerCommand::Resume);
        rig.wait("it plays", |s| s.is_playing && s.position > Duration::ZERO);
    }

    #[test]
    fn unplayable_tracks_do_not_clear_the_queue() {
        let rig = Rig::new();
        rig.errors
            .lock()
            .extend([Error::MediaFileNotFound, Error::MediaFileNotFound, Error::MediaFileNotFound]);
        let items = rig.play(5);
        rig.wait("it stops trying", |s| s.halted);
        assert_eq!(rig.loads.load(Ordering::SeqCst), 3);
        assert!(!rig.seen().stopped);
        rig.command(PlayerCommand::PauseOrResume);
        rig.wait("play tries again", |s| s.playing == Some(items[2].item_id));
    }

    #[test]
    fn a_track_that_the_server_refuses_is_skipped() {
        let rig = Rig::new();
        rig.errors.lock().extend(
            (0..=MAX_REFUSALS).map(|_| Error::AudioFetchingError(Box::new(ureq::Error::StatusCode(403)))),
        );
        let items = rig.play(2);
        rig.wait("the second track", |s| s.playing == Some(items[1].item_id));
    }

    #[test]
    fn goes_on_after_the_audio_device_fails() {
        let rig = Rig::new();
        let items = rig.play(2);
        rig.wait("it plays", |s| s.position > Duration::from_secs(1));
        rig.device.set(Device::Fails);
        rig.wait("it says so", |s| s.trouble == Some(Trouble::AudioOutput));
        let before = rig.seen().position;
        rig.device.set(Device::Works);
        rig.wait("it goes on", |s| s.trouble.is_none() && s.position > before);
        assert_eq!(rig.seen().playing, Some(items[0].item_id));
        assert_eq!(*rig.starts.lock(), [Duration::ZERO], "the track was not loaded again");
    }

    /// The default device changed to one that does not take the same format.
    #[test]
    fn reloads_at_the_same_position_for_another_format() {
        let rig = Rig::new();
        let items = rig.play(2);
        rig.wait("it plays", |s| s.position > Duration::from_secs(1));
        rig.device.format.lock().sample_rate = 48_000;
        rig.device.set(Device::Silent);
        rig.wait("it says so", |s| s.trouble.is_some());
        let before = rig.seen().position;
        rig.device.set(Device::Works);
        rig.wait("it goes on", |s| s.trouble.is_none() && s.is_playing && s.position > before);
        let starts = rig.starts.lock().clone();
        assert_eq!(starts.len(), 2);
        assert!(starts[1] >= before.saturating_sub(Duration::from_secs(1)), "{starts:?} {before:?}");
        assert_eq!(rig.seen().playing, Some(items[0].item_id));
    }
}
