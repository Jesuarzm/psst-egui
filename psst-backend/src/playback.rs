//! El token OAuth crudo no sirve para Login5: se reusan las credenciales guardadas de psst-gui.
//! El Player solo procesa comandos si su loop de eventos corre (`player.handle` en un hilo propio).

use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use librespot_core::FileId;
use psst_core::{
    audio::output::DefaultAudioOutput,
    cache::Cache,
    cdn::Cdn,
    item_id::{ItemId, ItemIdType},
    player::{item::PlaybackItem, queue::QueueBehavior, PlaybackConfig, Player, PlayerCommand, PlayerEvent, Trouble},
    session::{SessionConfig, SessionService},
};

#[derive(Clone, Default)]
pub struct QueueTrack {
    pub uri: String,
    pub title: String,
    pub artists: Vec<String>,
    pub artist_uris: Vec<String>,
    pub album: String,
    pub year: Option<i32>,
    pub duration: Duration,
    pub cover: Option<FileId>,
    pub cover_large: Option<FileId>,
}

impl From<&crate::library::TrackRef> for QueueTrack {
    fn from(t: &crate::library::TrackRef) -> Self {
        Self {
            uri: t.uri.clone(),
            title: t.name.clone(),
            artists: t.artists.clone(),
            artist_uris: t.artist_uris.clone(),
            duration: t.duration,
            album: t.album.clone(),
            year: t.year,
            cover: t.cover,
            cover_large: t.cover_large,
        }
    }
}

/// What to tell the user when the playback is interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// No network or no session; it goes on by itself when they are back.
    Reconnecting,
    /// Waiting for the audio device.
    AudioOutput,
    /// Several tracks in a row cannot be played.
    Unplayable,
}

#[derive(Clone)]
pub struct Status {
    pub playing: bool,
    pub position: Duration,
    /// when `position` was last set; see [`Status::live_position`]
    pub position_at: Option<Instant>,
    pub duration: Duration,
    pub volume: f64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub artists: Vec<String>,
    pub artist_uris: Vec<String>,
    pub album: Option<String>,
    pub year: Option<i32>,
    pub cover: Option<FileId>,
    pub cover_large: Option<FileId>,
    pub track_uri: Option<String>,
    pub queue_behavior: QueueBehavior,
    pub meta_rev: u64,
    pub notice: Option<Notice>,
}

/// The player reports its position about once a second: too coarse for word-by-word
/// lyrics. While playing, the position is advanced by the time since the last report,
/// up to [`MAX_EXTRAPOLATION`] (if reports stop, e.g. while buffering, it waits).
pub const MAX_EXTRAPOLATION: Duration = Duration::from_millis(1500);

pub fn extrapolate(position: Duration, since_report: Option<Duration>, playing: bool, duration: Duration) -> Duration {
    let Some(since) = since_report.filter(|_| playing) else {
        return position;
    };
    let live = position + since.min(MAX_EXTRAPOLATION);
    if duration.is_zero() { live } else { live.min(duration) }
}

impl Status {
    fn show(&mut self, meta: &QueueTrack) {
        self.title = Some(meta.title.clone());
        self.artist = (!meta.artists.is_empty()).then(|| crate::library::join_artists(&meta.artists));
        self.artists = meta.artists.clone();
        self.artist_uris = meta.artist_uris.clone();
        self.album = (!meta.album.is_empty()).then(|| meta.album.clone());
        self.year = meta.year;
        self.cover = meta.cover;
        self.cover_large = meta.cover_large;
        self.track_uri = Some(meta.uri.clone());
    }

    fn set_position(&mut self, position: Duration) {
        self.position = position;
        self.position_at = Some(Instant::now());
    }

    /// Current position, smoothed between player reports; use for anything timed finer
    /// than a second (lyrics). `position` stays the last reported value.
    pub fn live_position(&self) -> Duration {
        extrapolate(self.position, self.position_at.map(|t| t.elapsed()), self.playing, self.duration)
    }
}

impl Default for Status {
    fn default() -> Self {
        Self {
            playing: false,
            position: Duration::ZERO,
            position_at: None,
            duration: Duration::ZERO,
            volume: 1.0,
            title: None,
            artist: None,
            artists: Vec::new(),
            artist_uris: Vec::new(),
            album: None,
            year: None,
            cover: None,
            cover_large: None,
            track_uri: None,
            queue_behavior: QueueBehavior::Sequential,
            meta_rev: 0,
            notice: None,
        }
    }
}

#[derive(Clone)]
pub struct Playback {
    sender: Sender<PlayerEvent>,
    pub status: Arc<Mutex<Status>>,
    queue_meta: Arc<Mutex<HashMap<ItemId, QueueTrack>>>,
    upcoming: Arc<Mutex<Vec<ItemId>>>,
    notifier: Arc<Mutex<Option<crate::sysvolume::Notifier>>>,
    changed: Arc<tokio::sync::Notify>,
    track_tx: Arc<tokio::sync::watch::Sender<Option<String>>>,
    /// the playlist whose shuffle history records the tracks heard in the current queue
    history_playlist: Arc<Mutex<Option<String>>>,
}

/// Where a queue comes from, for the shuffle with memory.
#[derive(Clone, Copy, Default)]
pub struct QueueSource<'a> {
    /// the playlist (or `collection`) the tracks belong to; `None` = no history
    pub playlist: Option<&'a str>,
    /// no track picked by hand: in Random, start with a track not heard this cycle
    pub free_start: bool,
}

const UPCOMING_LIMIT: usize = 50;

impl Playback {
    pub fn connect() -> Self {
        let login_creds = crate::login::load_credentials()
            .expect("no saved credentials; log in first");
        let session = SessionService::with_config(SessionConfig {
            login_creds,
            proxy_url: None,
        });
        session.connected().expect("could not connect the audio session");

        let cdn = Cdn::new(session.clone(), None).expect("cdn");
        let cache_dir = format!("{}/.cache/psst-tui/audio", env::var("HOME").unwrap());
        std::fs::create_dir_all(&cache_dir).expect("could not create the cache directory");
        let cache = Cache::new(PathBuf::from(cache_dir)).expect("cache");
        let output = DefaultAudioOutput::open().expect("could not open the audio device");
        let player = Player::new(session, cdn, cache, PlaybackConfig::default(), &output);
        let sender = player.sender();

        let status = Arc::new(Mutex::new(Status::default()));
        let status_writer = status.clone();
        let queue_meta = Arc::new(Mutex::new(HashMap::new()));
        let queue_meta_reader = queue_meta.clone();
        let upcoming = Arc::new(Mutex::new(Vec::new()));
        let upcoming_writer = upcoming.clone();
        let notifier: Arc<Mutex<Option<crate::sysvolume::Notifier>>> = Arc::default();
        let notifier_reader = notifier.clone();
        let changed = Arc::new(tokio::sync::Notify::new());
        let changed_writer = changed.clone();
        let track_tx = Arc::new(tokio::sync::watch::channel(None).0);
        let track_writer = track_tx.clone();
        let history_playlist: Arc<Mutex<Option<String>>> = Arc::default();
        let history_reader = history_playlist.clone();

        let _ = thread::Builder::new().name("player-events".into()).spawn(move || {
            let _output = output;
            let mut player = player;
            // the track already recorded in the shuffle history, until the next one starts
            let mut recorded: Option<ItemId> = None;
            while let Some(event) = player.next_event() {
                if matches!(event, PlayerEvent::Tick) {
                    player.handle(event);
                    continue;
                }
                record_heard(&event, &mut recorded, &queue_meta_reader, &history_reader);
                // las Position mientras suena no avisan (la UI ya repinta sola); el resto sí.
                let is_position = matches!(event, PlayerEvent::Position { .. });
                update_status(&status_writer, &queue_meta_reader, &event);
                // en pausa la UI no repinta sola: una posición nueva (seek desde MPRIS) sí avisa
                let notify = !is_position || !status_writer.lock().unwrap().playing;
                player.handle(event);
                *upcoming_writer.lock().unwrap() =
                    player.upcoming(UPCOMING_LIMIT).iter().map(|i| i.item_id).collect();
                if notify {
                    if let Some(f) = notifier_reader.lock().unwrap().as_ref() {
                        f();
                    }
                    changed_writer.notify_one();
                    let track = status_writer.lock().unwrap().track_uri.clone();
                    track_writer.send_if_modified(|current| {
                        let modified = *current != track;
                        if modified {
                            *current = track;
                        }
                        modified
                    });
                }
            }
        });

        Self {
            sender,
            status,
            queue_meta,
            upcoming,
            notifier,
            changed,
            track_tx,
            history_playlist,
        }
    }

    pub fn changed(&self) -> Arc<tokio::sync::Notify> {
        self.changed.clone()
    }

    pub fn watch_track(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.track_tx.subscribe()
    }

    pub fn set_notifier(&self, notify: crate::sysvolume::Notifier) {
        *self.notifier.lock().unwrap() = Some(notify);
    }

    fn notify(&self) {
        if let Some(f) = self.notifier.lock().unwrap().as_ref() {
            f();
        }
        self.changed.notify_one();
    }

    /// A queue not tied to a playlist (search, artist, album): shuffles only spread artists.
    pub fn load_queue(&self, tracks: &[QueueTrack], position: usize) {
        self.load_queue_from(tracks, position, QueueSource::default());
    }

    pub fn load_queue_from(&self, tracks: &[QueueTrack], position: usize, source: QueueSource) {
        let mut items = Vec::with_capacity(tracks.len());
        let mut playable = Vec::with_capacity(tracks.len());
        let mut meta_by_id = HashMap::with_capacity(tracks.len());
        for track in tracks {
            if let Some(item) = to_item(&track.uri) {
                meta_by_id.insert(item.item_id, track.clone());
                items.push(item);
                playable.push(track.clone());
            }
        }
        if items.is_empty() {
            return;
        }
        *self.queue_meta.lock().unwrap() = meta_by_id;
        *self.history_playlist.lock().unwrap() = source.playlist.map(str::to_string);
        let hints = match source.playlist {
            Some(playlist) => crate::shuffle_history::hints_for(playlist, &playable),
            None => crate::shuffle_history::artist_hints(&playable),
        };
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::SetShuffleHints {
            hints,
            free_start: source.free_start,
        }));
        let position = position.min(items.len() - 1);
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::LoadQueue {
            items,
            position,
        }));
    }

    pub fn pause_or_resume(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::PauseOrResume));
    }

    pub fn play(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Resume));
    }

    pub fn pause(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Pause));
    }

    pub fn seek(&self, position: Duration) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Seek { position }));
    }

    /// Adelanta `Status.position` para que la barra no salte atrás; `seek` no lo hace a propósito (la reanudación espera la posición real).
    pub fn seek_to(&self, position: Duration) {
        let target = {
            let mut s = self.status.lock().unwrap();
            if s.title.is_none() {
                return;
            }
            let target = position.min(s.duration);
            s.set_position(target);
            target
        };
        self.seek(target);
    }

    pub fn seek_relative(&self, delta_secs: f64) {
        let pos = self.status.lock().unwrap().position.as_secs_f64();
        self.seek_to(Duration::from_secs_f64((pos + delta_secs).max(0.0)));
    }

    pub fn next(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Next));
    }

    pub fn previous(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Previous));
    }

    pub fn upcoming(&self) -> Vec<(usize, QueueTrack)> {
        let ids = self.upcoming.lock().unwrap().clone();
        let meta = self.queue_meta.lock().unwrap();
        ids.iter()
            .enumerate()
            .filter_map(|(i, id)| meta.get(id).map(|t| (i + 1, t.clone())))
            .collect()
    }

    pub fn skip_ahead(&self, count: usize) {
        let _ = self
            .sender
            .send(PlayerEvent::Command(PlayerCommand::SkipAhead { count }));
    }

    pub fn stop(&self) {
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::Stop));
    }

    pub fn set_volume(&self, volume: f64) {
        let volume = volume.clamp(0.0, 1.0);
        self.status.lock().unwrap().volume = volume;
        let _ = self.sender.send(PlayerEvent::Command(PlayerCommand::SetVolume { volume }));
    }

    pub fn cycle_queue_behavior(&self) {
        let next = match self.status.lock().unwrap().queue_behavior {
            QueueBehavior::Sequential => QueueBehavior::Random,
            QueueBehavior::Random => QueueBehavior::LoopAll,
            QueueBehavior::LoopAll => QueueBehavior::LoopTrack,
            QueueBehavior::LoopTrack => QueueBehavior::Sequential,
        };
        self.set_queue_behavior(next);
    }

    pub fn update_track_artists(&self, uri: &str, artists: Vec<String>, artist_uris: Vec<String>) {
        for meta in self.queue_meta.lock().unwrap().values_mut() {
            if meta.uri == uri {
                meta.artists = artists.clone();
                meta.artist_uris = artist_uris.clone();
            }
        }
        let mut s = self.status.lock().unwrap();
        if s.track_uri.as_deref() == Some(uri) {
            s.artist = Some(crate::library::join_artists(&artists));
            s.artists = artists;
            s.artist_uris = artist_uris;
            s.meta_rev += 1;
            drop(s);
            self.notify();
        }
    }

    /// Tracks without metadata yet: the current one and the next ones.
    pub fn pending_tracks(&self) -> Vec<String> {
        let current = self.status.lock().unwrap().track_uri.clone();
        let ids: Vec<ItemId> = current
            .and_then(|uri| to_item(&uri))
            .map(|item| item.item_id)
            .into_iter()
            .chain(self.upcoming.lock().unwrap().iter().copied())
            .collect();
        let meta = self.queue_meta.lock().unwrap();
        ids.iter().filter_map(|id| meta.get(id)).filter(|t| t.title.is_empty()).map(|t| t.uri.clone()).collect()
    }

    /// Metadata that arrived late, for the queue and the current track.
    pub fn update_tracks(&self, tracks: &[crate::library::TrackRef]) {
        let mut current = None;
        {
            let playing = self.status.lock().unwrap().track_uri.clone();
            let mut queue = self.queue_meta.lock().unwrap();
            for track in tracks {
                let Some(meta) = to_item(&track.uri).and_then(|item| queue.get_mut(&item.item_id)) else { continue };
                *meta = QueueTrack::from(track);
                if playing.as_deref() == Some(&track.uri) {
                    current = Some(meta.clone());
                }
            }
        }
        if let Some(meta) = current {
            let mut s = self.status.lock().unwrap();
            if s.track_uri.as_deref() == Some(&meta.uri) {
                s.show(&meta);
                s.meta_rev += 1;
            }
        }
        self.notify();
    }

    pub fn set_queue_behavior(&self, behavior: QueueBehavior) {
        self.status.lock().unwrap().queue_behavior = behavior;
        let _ = self
            .sender
            .send(PlayerEvent::Command(PlayerCommand::SetQueueBehavior { behavior }));
    }
}

fn to_item(track_uri: &str) -> Option<PlaybackItem> {
    let id62 = track_uri.strip_prefix("spotify:track:")?;
    let item_id = ItemId::from_base62(id62, ItemIdType::Track)?;
    Some(PlaybackItem {
        item_id,
        norm_level: psst_core::audio::normalize::NormalizationLevel::Track,
    })
}

/// Records the current track in the shuffle history once it has played long enough.
fn record_heard(
    event: &PlayerEvent,
    recorded: &mut Option<ItemId>,
    queue_meta: &Arc<Mutex<HashMap<ItemId, QueueTrack>>>,
    history_playlist: &Arc<Mutex<Option<String>>>,
) {
    match event {
        PlayerEvent::Playing { .. } => *recorded = None,
        PlayerEvent::Position { path, position } => {
            if *recorded == Some(path.item_id) || *position < crate::shuffle_history::heard_threshold(path.duration) {
                return;
            }
            *recorded = Some(path.item_id);
            let Some(playlist) = history_playlist.lock().unwrap().clone() else { return };
            let Some(uri) = queue_meta.lock().unwrap().get(&path.item_id).map(|m| m.uri.clone()) else { return };
            crate::shuffle_history::record(&playlist, &uri);
        }
        _ => {}
    }
}

fn show_waiting_track(s: &mut Status, queue_meta: &Mutex<HashMap<ItemId, QueueTrack>>, id: ItemId) {
    s.position_at = None;
    if let Some(meta) = queue_meta.lock().unwrap().get(&id) {
        if s.track_uri.as_deref() != Some(&meta.uri) {
            s.position = Duration::ZERO;
            s.duration = meta.duration;
        }
        s.show(meta);
    }
}

fn update_status(
    status: &Arc<Mutex<Status>>,
    queue_meta: &Arc<Mutex<HashMap<ItemId, QueueTrack>>>,
    event: &PlayerEvent,
) {
    let mut s = status.lock().unwrap();
    match event {
        // nothing sounds yet: show the track that is being loaded
        PlayerEvent::Waiting { item, paused } => {
            s.playing = !paused;
            s.notice = s.notice.filter(|n| *n != Notice::Unplayable);
            show_waiting_track(&mut s, queue_meta, item.item_id);
        }
        PlayerEvent::Halted { item } => {
            s.playing = false;
            s.notice = Some(Notice::Unplayable);
            show_waiting_track(&mut s, queue_meta, item.item_id);
        }
        PlayerEvent::Trouble(trouble) => {
            s.notice = trouble.map(|t| match t {
                Trouble::Connection => Notice::Reconnecting,
                Trouble::AudioOutput => Notice::AudioOutput,
            });
        }
        PlayerEvent::Playing { path, position } | PlayerEvent::Resuming { path, position } => {
            s.playing = true;
            s.set_position(*position);
            s.duration = path.duration;
            s.notice = s.notice.filter(|n| *n != Notice::Unplayable);
            if let Some(meta) = queue_meta.lock().unwrap().get(&path.item_id) {
                s.show(meta);
            }
        }
        PlayerEvent::Position { path, position } => {
            s.set_position(*position);
            s.duration = path.duration;
        }
        PlayerEvent::Pausing { path, position } => {
            s.playing = false;
            s.set_position(*position);
            s.duration = path.duration;
        }
        PlayerEvent::EndOfTrack => {
            // no se borran title/track_uri: la siguiente pista llega enseguida y así no parpadea.
            s.playing = false;
            s.set_position(Duration::ZERO);
        }
        PlayerEvent::Stopped => {
            let volume = s.volume;
            let queue_behavior = s.queue_behavior;
            let meta_rev = s.meta_rev;
            *s = Status {
                volume,
                queue_behavior,
                meta_rev,
                ..Status::default()
            };
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruptions_show_in_the_status() {
        let uri = "spotify:track:0000000000000000000001";
        let item = to_item(uri).unwrap();
        let queued = QueueTrack { uri: uri.into(), title: "Invented title".into(), ..Default::default() };
        let queue = Arc::new(Mutex::new(HashMap::from([(item.item_id, queued)])));
        let status = Arc::new(Mutex::new(Status::default()));
        let seen = |event: PlayerEvent| {
            update_status(&status, &queue, &event);
            let s = status.lock().unwrap();
            (s.playing, s.title.clone().unwrap_or_default(), s.notice)
        };
        let title = || "Invented title".to_string();
        assert_eq!(seen(PlayerEvent::Waiting { item, paused: false }), (true, title(), None));
        assert_eq!(
            seen(PlayerEvent::Trouble(Some(Trouble::Connection))),
            (true, title(), Some(Notice::Reconnecting))
        );
        assert_eq!(seen(PlayerEvent::Waiting { item, paused: true }), (false, title(), Some(Notice::Reconnecting)));
        assert_eq!(seen(PlayerEvent::Trouble(None)), (false, title(), None));
        assert_eq!(seen(PlayerEvent::Halted { item }), (false, title(), Some(Notice::Unplayable)));
        assert_eq!(seen(PlayerEvent::Waiting { item, paused: false }), (true, title(), None));
    }

    #[test]
    fn extrapolated_position() {
        let ms = Duration::from_millis;
        // paused or never reported: the reported value
        assert_eq!(extrapolate(ms(10_000), Some(ms(700)), false, ms(60_000)), ms(10_000));
        assert_eq!(extrapolate(ms(10_000), None, true, ms(60_000)), ms(10_000));
        // playing: advances with time, capped after reports stop and at the track end
        assert_eq!(extrapolate(ms(10_000), Some(ms(700)), true, ms(60_000)), ms(10_700));
        assert_eq!(extrapolate(ms(10_000), Some(ms(9_000)), true, ms(60_000)), ms(10_000) + MAX_EXTRAPOLATION);
        assert_eq!(extrapolate(ms(59_800), Some(ms(700)), true, ms(60_000)), ms(60_000));
        assert_eq!(extrapolate(ms(1_000), Some(ms(500)), true, Duration::ZERO), ms(1_500));
    }
}
