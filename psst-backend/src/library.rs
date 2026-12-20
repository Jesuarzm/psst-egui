//! Sesión aparte (protocolo de librespot) solo para leer la librería: el OAuth normal sirve acá, el approval que falta es solo para audio.

use std::{
    collections::{HashMap, HashSet},
    env,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::Duration,
};

use futures::{stream, StreamExt};
use librespot_core::{
    authentication::Credentials, cache::Cache, config::SessionConfig, date::Date,
    error::ErrorKind, session::Session, spotify_id::SpotifyId, FileId,
};
use librespot_metadata::{Metadata, Playlist as LsPlaylist, Track as LsTrack};
use librespot_protocol::{context_page::ContextPage, playlist4_external::SelectedListContent};
use protobuf::Message;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::track_meta::{FetchError, REQUEST_TIMEOUT};

const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
const NAME_CONCURRENCY: usize = 24;

/// Playlist "DJ" de Spotify: `LsPlaylist::get()` siempre le da 0 tracks, por eso se filtra.
const DJ_PLAYLIST_ID: &str = "37i9dQZF1EYkqdzj48dyYq";

#[derive(Clone, Serialize, Deserialize)]
struct CachedTrackData {
    name: String,
    duration_ms: u64,
    /// se sigue escribiendo por compatibilidad con caches de versiones viejas.
    artist: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artist_uris: Vec<String>,
    album: String,
    year: Option<i32>,
    cover: Option<[u8; 20]>,
    cover_large: Option<[u8; 20]>,
}

impl CachedTrackData {
    fn artists(&self) -> Vec<String> {
        if !self.artists.is_empty() {
            self.artists.clone()
        } else if !self.artist.is_empty() {
            vec![self.artist.clone()]
        } else {
            Vec::new()
        }
    }
}

pub fn join_artists(artists: &[String]) -> String {
    artists.join(", ")
}

fn track_cache_path() -> String {
    let dir = format!("{}/.cache/psst-tui", env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}/track-cache.json")
}

fn track_cache() -> &'static Mutex<HashMap<String, CachedTrackData>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedTrackData>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let data = std::fs::read_to_string(track_cache_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Mutex::new(data)
    })
}

fn persist_track_cache(cache: &HashMap<String, CachedTrackData>) {
    if let Ok(json) = serde_json::to_string(cache) {
        let _ = std::fs::write(track_cache_path(), json);
    }
}

fn cached_to_track_ref(uri: &str, added_at: Option<String>, data: &CachedTrackData) -> TrackRef {
    let artists = data.artists();
    TrackRef {
        name: data.name.clone(),
        uri: uri.to_string(),
        duration: Duration::from_millis(data.duration_ms),
        artist: join_artists(&artists),
        artists,
        artist_uris: data.artist_uris.clone(),
        album: data.album.clone(),
        year: data.year,
        cover: data.cover.map(FileId),
        cover_large: data.cover_large.map(FileId),
        added_at,
    }
}

#[derive(Clone)]
pub struct PlaylistRef {
    pub name: String,
    pub uri: String,
    pub track_count: i32,
    pub cover_url: Option<String>,
    pub fallback_cover: Option<FileId>,
    pub description: String,
    pub owner: String,
    pub revision: String,
}

#[derive(Clone)]
pub struct TrackRef {
    /// Empty while the metadata is pending; see [`crate::track_meta`].
    pub name: String,
    pub uri: String,
    pub duration: Duration,
    pub artist: String,
    pub artists: Vec<String>,
    pub artist_uris: Vec<String>,
    pub album: String,
    pub year: Option<i32>,
    pub cover: Option<FileId>,
    pub cover_large: Option<FileId>,
    pub added_at: Option<String>,
}

pub fn has_cached_credentials() -> bool {
    let home = env::var("HOME").unwrap_or_default();
    std::path::Path::new(&format!("{home}/.cache/spotify-client/credentials.json")).exists()
}

pub async fn connect() -> Session {
    let cache_dir = format!("{}/.cache/spotify-client", env::var("HOME").unwrap());
    let cache = Cache::new(Some(&cache_dir), None, None, None).expect("cache");

    let credentials = if let Some(creds) = cache.credentials() {
        creds
    } else {
        println!("Library login via OAuth...");
        librespot_oauth::OAuthClientBuilder::new(CLIENT_ID, REDIRECT_URI, vec!["streaming"])
            .open_in_browser()
            .build()
            .and_then(|c| c.get_access_token())
            .map(|t| Credentials::with_access_token(t.access_token))
            .expect("library OAuth login failed")
    };

    let session = Session::new(SessionConfig::default(), Some(cache));
    session
        .connect(credentials, true)
        .await
        .inspect_err(|e| log::error!("library session: could not connect: {e}"))
        .expect("could not connect the library session");
    crate::logfile::hide(&session.username());
    log::info!("library session: connected");
    session
}

pub fn liked_playlist(username: String) -> PlaylistRef {
    PlaylistRef {
        name: "♥ Liked Songs".to_string(),
        uri: "collection".to_string(),
        track_count: 0,
        cover_url: None,
        fallback_cover: None,
        description: String::new(),
        owner: username,
        revision: String::new(),
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PlaylistCache {
    user: String,
    playlists: Vec<CachedPlaylist>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct CachedPlaylist {
    uri: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    revision: String,
    name: String,
    track_count: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_cover: Option<[u8; 20]>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    owner: String,
}

impl CachedPlaylist {
    fn new(p: PlaylistRef, revision: String) -> Self {
        Self {
            uri: p.uri,
            revision,
            name: p.name,
            track_count: p.track_count,
            cover_url: p.cover_url,
            fallback_cover: p.fallback_cover.map(|f| f.0),
            description: p.description,
            owner: p.owner,
        }
    }

    fn to_ref(&self) -> PlaylistRef {
        PlaylistRef {
            name: self.name.clone(),
            uri: self.uri.clone(),
            track_count: self.track_count,
            cover_url: self.cover_url.clone(),
            fallback_cover: self.fallback_cover.map(FileId),
            description: self.description.clone(),
            owner: self.owner.clone(),
            revision: self.revision.clone(),
        }
    }
}

fn playlist_cache_path() -> String {
    let dir = format!("{}/.cache/psst-tui", env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}/playlist-cache.json")
}

fn load_playlist_cache(username: &str) -> Option<PlaylistCache> {
    let data = std::fs::read_to_string(playlist_cache_path()).ok()?;
    let cache: PlaylistCache = serde_json::from_str(&data).ok()?;
    (cache.user == username).then_some(cache)
}

fn persist_playlist_cache(cache: &PlaylistCache) {
    let Ok(json) = serde_json::to_string(cache) else { return };
    let path = playlist_cache_path();
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn cached_playlists(username: &str) -> Option<Vec<PlaylistRef>> {
    let cache = load_playlist_cache(username)?;
    let mut out = vec![liked_playlist(username.to_string())];
    out.extend(cache.playlists.iter().map(CachedPlaylist::to_ref));
    Some(out)
}

/// Puts `playlist` in the on-disk list (replacing the entry with the same URI, or at the end)
/// after a change made from the app, so a restart shows it before the next refresh.
pub fn cache_upsert(username: &str, playlist: &PlaylistRef) {
    let Some(mut cache) = load_playlist_cache(username) else { return };
    // empty revision: the next refresh fetches it again
    let entry = CachedPlaylist::new(playlist.clone(), String::new());
    match cache.playlists.iter_mut().find(|p| p.uri == playlist.uri) {
        Some(existing) => *existing = entry,
        None => cache.playlists.push(entry),
    }
    persist_playlist_cache(&cache);
}

/// Drops `uri` from the on-disk list.
pub fn cache_remove(username: &str, uri: &str) {
    let Some(mut cache) = load_playlist_cache(username) else { return };
    cache.playlists.retain(|p| p.uri != uri);
    persist_playlist_cache(&cache);
}

pub async fn refresh_playlists(session: &Session) -> Option<Vec<PlaylistRef>> {
    let username = session.username();
    let old_list = load_playlist_cache(&username).map(|c| c.playlists).unwrap_or_default();
    let old: HashMap<&str, &CachedPlaylist> = old_list.iter().map(|p| (p.uri.as_str(), p)).collect();

    // el rootlist es protobuf (SelectedListContent), no JSON como get_context.
    let bytes = match session.spclient().get_rootlist(0, Some(200)).await {
        Ok(bytes) => bytes,
        Err(e) => {
            log::warn!("playlists: could not read the playlist list (rootlist): {e}");
            return None;
        }
    };
    let content = match SelectedListContent::parse_from_bytes(&bytes) {
        Ok(content) => content,
        Err(e) => {
            log::warn!("playlists: unreadable rootlist: {e}");
            return None;
        }
    };

    // `decorate=revision` manda un meta_item por item, en el mismo orden.
    let items = &content.contents.items;
    let metas = &content.contents.meta_items;
    let aligned = metas.len() == items.len();

    let (mut reused, mut fetched, mut kept) = (0, 0, 0);
    let mut entries = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Some(uri) = item.uri.as_deref() else {
            continue;
        };
        let Some(id_str) = uri.strip_prefix("spotify:playlist:") else {
            continue;
        };
        if id_str == DJ_PLAYLIST_ID {
            continue;
        }
        let revision = if aligned { hex(metas[i].revision()) } else { String::new() };
        let cached = old.get(uri).copied();
        if let Some(c) = cached.filter(|c| !revision.is_empty() && c.revision == revision) {
            reused += 1;
            entries.push(c.clone());
        } else if let Some(p) = playlist_ref(session, uri).await {
            fetched += 1;
            entries.push(CachedPlaylist::new(p, revision));
        } else if let Some(c) = cached {
            // falló: queda la de antes con su revisión vieja, para reintentarla en el próximo arranque.
            kept += 1;
            entries.push(c.clone());
        }
    }
    log::info!("playlists: {reused} unchanged, {fetched} fetched from Spotify, {kept} kept from cache after errors");

    let mut out = vec![liked_playlist(username.clone())];
    out.extend(entries.iter().map(CachedPlaylist::to_ref));
    if entries != old_list {
        persist_playlist_cache(&PlaylistCache { user: username, playlists: entries });
    }
    Some(out)
}

pub async fn playlist_ref(session: &Session, uri: &str) -> Option<PlaylistRef> {
    let id = SpotifyId::from_base62(uri.strip_prefix("spotify:playlist:")?).ok()?;
    let p = match LsPlaylist::get(session, &id).await {
        Ok(p) => p,
        Err(e) => {
            log::warn!("playlists: could not read a playlist: {e}");
            return None;
        }
    };
    let cover_url = p
        .attributes
        .picture_sizes
        .iter()
        .find(|pic| pic.target_name == "small")
        .or_else(|| p.attributes.picture_sizes.first())
        .map(|pic| pic.url.clone());

    let fallback_cover = if cover_url.is_none() {
        first_track_cover(session, &p).await
    } else {
        None
    };

    Some(PlaylistRef {
        name: p.name().to_string(),
        uri: uri.to_string(),
        track_count: p.length,
        cover_url,
        fallback_cover,
        description: strip_html(&p.attributes.description),
        owner: p.id.username.clone(),
        revision: String::new(),
    })
}

fn artist_uris_of(artists: &[librespot_metadata::artist::Artist]) -> Vec<String> {
    artists
        .iter()
        .filter_map(|a| a.id.to_base62().ok())
        .map(|id| format!("spotify:artist:{id}"))
        .collect()
}

fn strip_html(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut in_tag = false;
    for c in raw.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => text.push(c),
            _ => {}
        }
    }
    decode_entities(&text).trim().to_string()
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let decoded = after[1..].find(';').filter(|&end| end <= 10).and_then(|end| {
            let name = &after[1..=end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            }?;
            Some((ch, end + 2))
        });
        match decoded {
            Some((ch, len)) => {
                out.push(ch);
                rest = &after[len..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::strip_html;

    /// Needs the network and a saved login (use a copied `HOME`); reads two tracks.
    /// The requests go over HTTP with their own token, so they must survive the loss of the
    /// connection to the access point.
    #[tokio::test]
    #[ignore]
    async fn live_requests_without_the_session_connection() {
        let uris = std::env::var("TRACKS_PROBE").expect("TRACKS_PROBE=uri,uri");
        let (first, second) = uris.split_once(',').unwrap();
        let session = super::connect().await;
        assert!(super::fetch_track(&session, first).await.is_ok());
        session.shutdown();
        assert!(session.is_invalid());
        assert!(super::fetch_track(&session, second).await.is_ok());
    }

    #[test]
    fn limpia_html_de_descripciones() {
        assert_eq!(
            strip_html("<a href=spotify:playlist:x>Bad Omens</a>, <a href=spotify:playlist:y>Spiritbox</a> &amp; más"),
            "Bad Omens, Spiritbox & más"
        );
        assert_eq!(strip_html("It&#x27;s &#39;ok&#39; &lt;3"), "It's 'ok' <3");
        assert_eq!(strip_html("AT&T sin cerrar &"), "AT&T sin cerrar &");
        assert_eq!(strip_html(""), "");
    }
}

async fn first_track_cover(session: &Session, playlist: &LsPlaylist) -> Option<FileId> {
    let first_uri = playlist.tracks().next()?.to_uri().ok()?;

    if let Some(cached) = track_cache().lock().unwrap().get(&first_uri) {
        return cached.cover.map(FileId);
    }

    let id62 = first_uri.strip_prefix("spotify:track:")?;
    let id = SpotifyId::from_base62(id62).ok()?;
    let track = LsTrack::get(session, &id).await.ok()?;
    track.album.covers.iter().min_by_key(|c| c.width).map(|c| c.id)
}

/// The tracks of a playlist, or `None` if it could not be read.  Those whose metadata did not
/// arrive in time have an empty name.
pub async fn tracks(session: &Session, uri: &str) -> Option<Vec<TrackRef>> {
    let items: Vec<(String, Option<i64>)> = if uri == "collection" {
        liked_track_uris(session).await?
    } else {
        let id = SpotifyId::from_base62(uri.strip_prefix("spotify:playlist:")?).ok()?;
        let playlist = match timeout(REQUEST_TIMEOUT, LsPlaylist::get(session, &id)).await {
            Ok(Ok(playlist)) => playlist,
            Ok(Err(e)) => {
                log::warn!("playlists: could not read the tracks of a playlist: {e}");
                return None;
            }
            Err(_) => {
                log::warn!("playlists: no answer when reading the tracks of a playlist");
                return None;
            }
        };
        playlist
            .contents
            .items
            .iter()
            .filter_map(|item| {
                let uri = item.id.to_uri().ok()?;
                Some((uri, Some(item.attributes.timestamp.as_timestamp_ms())))
            })
            .collect()
    };
    Some(resolve_tracks(session, items).await)
}

fn format_added_at(ms: i64) -> Option<String> {
    let d = Date::from_timestamp_ms(ms).ok()?.as_utc();
    Some(format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day()))
}

/// Limits for the tracks asked for before showing a playlist; the rest come later, in order
/// (see [`crate::track_meta`]).  librespot refuses more than 300 requests in 30 seconds.
const FIRST_PASS: usize = 200;
const FIRST_PASS_TIME: Duration = Duration::from_secs(6);

async fn resolve_tracks(session: &Session, items: Vec<(String, Option<i64>)>) -> Vec<TrackRef> {
    let mut missing: Vec<String> = {
        let cache = track_cache().lock().unwrap();
        items.iter().filter(|(uri, _)| !cache.contains_key(uri)).map(|(uri, _)| uri.clone()).collect()
    };
    let total = missing.len();
    missing.truncate(FIRST_PASS);

    let limited = AtomicBool::new(false);
    let fetched: Vec<TrackRef> = stream::iter(missing)
        .map(|uri| {
            let limited = &limited;
            async move {
                if limited.load(Ordering::Relaxed) {
                    return None;
                }
                let result = timeout(REQUEST_TIMEOUT, fetch_track(session, &uri)).await.ok()?;
                if result.as_ref().is_err_and(|e| *e == FetchError::RateLimited) {
                    limited.store(true, Ordering::Relaxed);
                }
                result.ok()
            }
        })
        .buffer_unordered(NAME_CONCURRENCY)
        .take_until(tokio::time::sleep(FIRST_PASS_TIME))
        .filter_map(|track| async { track })
        .collect()
        .await;
    if total > 0 {
        log::info!("metadata: {} of {total} new tracks read, the rest will follow", fetched.len());
    }
    remember_tracks(&fetched, true);

    let cache = track_cache().lock().unwrap();
    items
        .into_iter()
        .map(|(uri, added_at_ms)| {
            let added_at = added_at_ms.and_then(format_added_at);
            match cache.get(&uri) {
                Some(data) => cached_to_track_ref(&uri, added_at, data),
                None => pending_track(uri, added_at),
            }
        })
        .collect()
}

/// Asks Spotify for a track, once.
pub(crate) async fn fetch_track(session: &Session, uri: &str) -> Result<TrackRef, FetchError> {
    let id = uri
        .strip_prefix("spotify:track:")
        .and_then(|id| SpotifyId::from_base62(id).ok())
        .ok_or(FetchError::Gone)?;
    let t = LsTrack::get(session, &id).await.map_err(|e| match e.kind {
        ErrorKind::ResourceExhausted => FetchError::RateLimited,
        ErrorKind::NotFound | ErrorKind::InvalidArgument => FetchError::Gone,
        _ => {
            log::warn!("metadata: could not read a track: {e}");
            FetchError::Temporary
        }
    })?;
    if t.name.is_empty() {
        return Err(FetchError::Gone);
    }
    let artists: Vec<String> = t.artists.iter().map(|a| a.name.clone()).collect();
    Ok(TrackRef {
        uri: uri.to_string(),
        duration: Duration::from_millis(t.duration.max(0) as u64),
        artist: join_artists(&artists),
        artists,
        artist_uris: artist_uris_of(&t.artists),
        year: (t.album.date.year() != 0).then(|| t.album.date.year()),
        cover: t.album.covers.iter().min_by_key(|c| c.width).map(|c| c.id),
        cover_large: t.album.covers.iter().max_by_key(|c| c.width).map(|c| c.id),
        album: t.album.name,
        name: t.name,
        added_at: None,
    })
}

/// Adds tracks to the cache.  Only what was really read: a track that failed or is not
/// available is asked for again next time.
pub(crate) fn remember_tracks(tracks: &[TrackRef], write: bool) {
    static UNWRITTEN: AtomicBool = AtomicBool::new(false);
    let mut cache = track_cache().lock().unwrap();
    for t in tracks.iter().filter(|t| !t.duration.is_zero()) {
        let data = CachedTrackData {
            name: t.name.clone(),
            duration_ms: t.duration.as_millis() as u64,
            artist: t.artists.first().cloned().unwrap_or_default(),
            artists: t.artists.clone(),
            artist_uris: t.artist_uris.clone(),
            album: t.album.clone(),
            year: t.year,
            cover: t.cover.map(|f| f.0),
            cover_large: t.cover_large.map(|f| f.0),
        };
        cache.insert(t.uri.clone(), data);
        UNWRITTEN.store(true, Ordering::Relaxed);
    }
    if write && UNWRITTEN.swap(false, Ordering::Relaxed) {
        persist_track_cache(&cache);
    }
}

/// Una petición por canción reproducida, nunca en lote: en lote vuelven los 429.
pub async fn backfill_artists_loop(session: Session, playback: crate::playback::Playback) {
    let mut tried: HashSet<String> = HashSet::new();
    let mut track = playback.watch_track();
    while track.changed().await.is_ok() {
        let Some(uri) = track.borrow_and_update().clone() else { continue };
        let stale = track_cache()
            .lock()
            .unwrap()
            .get(&uri)
            .is_some_and(|d| d.artists.is_empty() || d.artist_uris.is_empty());
        if !stale || !tried.insert(uri.clone()) {
            continue;
        }
        if let Some((artists, uris)) = refresh_cached_artists(&session, &uri).await {
            playback.update_track_artists(&uri, artists, uris);
        }
    }
}

async fn refresh_cached_artists(session: &Session, uri: &str) -> Option<(Vec<String>, Vec<String>)> {
    let id = SpotifyId::from_base62(uri.strip_prefix("spotify:track:")?).ok()?;
    let track = LsTrack::get(session, &id).await.ok()?;
    let artists: Vec<String> = track.artists.iter().map(|a| a.name.clone()).collect();
    let uris = artist_uris_of(&track.artists);
    if artists.is_empty() {
        return None;
    }
    let mut cache = track_cache().lock().unwrap();
    if let Some(entry) = cache.get_mut(uri) {
        entry.artists = artists.clone();
        entry.artist_uris = uris.clone();
        persist_track_cache(&cache);
    }
    Some((artists, uris))
}

/// A track whose metadata has not arrived yet.
pub(crate) fn pending_track(uri: String, added_at: Option<String>) -> TrackRef {
    TrackRef {
        name: String::new(),
        uri,
        duration: Duration::ZERO,
        artist: String::new(),
        artists: Vec::new(),
        artist_uris: Vec::new(),
        album: String::new(),
        year: None,
        cover: None,
        cover_large: None,
        added_at,
    }
}

/// A track that Spotify does not know (removed, a local file, an episode).
pub(crate) fn unavailable_track(uri: String) -> TrackRef {
    TrackRef { name: t!("backend.track_unavailable").to_string(), ..pending_track(uri, None) }
}

pub async fn liked_uri_set(session: &Session) -> HashSet<String> {
    liked_track_uris(session).await.unwrap_or_default().into_iter().map(|(uri, _)| uri).collect()
}

async fn liked_track_uris(session: &Session) -> Option<Vec<(String, Option<i64>)>> {
    let username = session.username();
    let collection_uri = format!("spotify:user:{username}:collection");
    let ctx = match timeout(REQUEST_TIMEOUT, session.spclient().get_context(&collection_uri)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            log::warn!("liked songs: could not read the collection: {e}");
            return None;
        }
        Err(_) => {
            log::warn!("liked songs: no answer when reading the collection");
            return None;
        }
    };

    let mut out = Vec::new();
    let mut next_page_url = None;
    for page in &ctx.pages {
        collect_uris(page, &mut out);
        if page.next_page_url.is_some() {
            next_page_url = page.next_page_url.clone();
        }
    }
    // tope de páginas por si `next_page_url` formara un ciclo.
    let mut guard = 0;
    while let Some(url) = next_page_url.take() {
        guard += 1;
        if guard > 500 {
            break;
        }
        let Ok(bytes) = session.spclient().get_next_page(&url).await else {
            break;
        };
        let json = String::from_utf8_lossy(&bytes);
        let Ok(page) = protobuf_json_mapping::parse_from_str::<ContextPage>(&json) else {
            break;
        };
        collect_uris(&page, &mut out);
        next_page_url = page.next_page_url.clone();
    }
    Some(out)
}

fn collect_uris(page: &ContextPage, out: &mut Vec<(String, Option<i64>)>) {
    for t in &page.tracks {
        if let Some(uri) = &t.uri {
            let added_at = t.metadata.get("added_at").and_then(|s| s.parse::<i64>().ok());
            out.push((uri.clone(), added_at));
        }
    }
}
