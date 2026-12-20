#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("../locales", fallback = "en");

mod anim;
mod browse_view;
mod connection;
mod fonts;
mod image_cache;
mod karaoke;
mod lyrics_anim;
mod lyrics_status;
mod overlay;
mod playlist_edit;
mod reorder;
mod search_view;
mod settings_ui;
mod sidebar;
mod theme;

use std::collections::{HashMap, HashSet};

use eframe::egui;
use librespot_core::FileId;
use psst_core::player::queue::QueueBehavior;
use psst_backend::{
    actions,
    cover,
    library::{self, PlaylistRef, TrackRef},
    login,
    lyrics::{self, LyricLine},
    mpris,
    net,
    playback::{Notice, Playback, QueueSource, QueueTrack},
    resume, romanize, search, settings, sysvolume::SystemVolume, track_meta::TrackLoader, translate,
};

use lyrics_status::LyricsStatus;

/// An answer from the lyrics thread.
struct LyricsMsg {
    /// the search it belongs to; older ones are ignored
    search: u64,
    found: LyricsFound,
}

enum LyricsFound {
    /// lyrics and their pronunciation, line by line; `more`: still looking for better ones
    Lyrics { lyrics: Box<lyrics::Lyrics>, pronunciation: Pronunciation, more: bool },
    /// the ones already shown are the best there is
    KeepCurrent,
    Miss(lyrics::Miss),
    /// "Try another source" found none
    NoOther(lyrics::Miss),
}

#[derive(Default)]
struct Pronunciation {
    lines: Vec<String>,
    /// at least in part, it came with the lyrics
    from_source: bool,
}

impl LyricsFound {
    fn lyrics(lyrics: lyrics::Lyrics, more: bool) -> Self {
        let texts: Vec<String> = lyrics.lines.iter().map(|line| line.text.clone()).collect();
        let (lines, from_source) = romanize::pronunciation(&texts, lyrics.romanization.as_deref());
        LyricsFound::Lyrics { pronunciation: Pronunciation { lines, from_source }, lyrics: Box::new(lyrics), more }
    }
}

/// An answer from the translation thread.
struct TranslationMsg {
    /// the request it belongs to; older ones are ignored
    request: u64,
    /// `Ok(None)`: bajo demanda y sin traducción guardada (no se pidió nada).
    result: Result<Option<translate::Translation>, String>,
}

/// Source of the lyrics under the title, linked to its project. With a credit (Unison's terms
/// ask for it next to the lyrics), also who submitted them.
fn lyrics_source_line(ui: &mut egui::Ui, source: lyrics::LyricsSource, credit: Option<&lyrics::Credit>) {
    let part = |ui: &mut egui::Ui, text: String, url: Option<&str>| {
        let text = egui::RichText::new(text).small();
        match url {
            Some(url) => ui.hyperlink_to(text, url),
            None => ui.label(text.weak()),
        };
    };
    let Some(credit) = credit else {
        part(ui, source.label().to_string(), source.url());
        return;
    };
    part(ui, t!("lyrics.from_source", source = source.label()).to_string(), credit.url.as_deref().or(source.url()));
    if let Some(name) = &credit.contributor {
        part(ui, "·".to_string(), None);
        part(ui, t!("lyrics.submitted_by", name = name).to_string(), credit.contributor_url.as_deref());
    }
}

enum TranslationNote {
    /// the translation shown and the language asked for
    Shown(translate::Origin, String),
    OffToSaveQuota,
}

impl TranslationNote {
    fn text(&self, source: Option<lyrics::LyricsSource>) -> String {
        use translate::Origin;
        match self {
            TranslationNote::Shown(Origin::AlreadyInTarget, lang) => {
                t!("lyrics.already_in_target", lang = translate::language_name(lang)).to_string()
            }
            TranslationNote::Shown(Origin::LyricsSource, _) => {
                t!("lyrics.translation_from", source = source.map_or("", |s| s.label())).to_string()
            }
            TranslationNote::Shown(Origin::Saved, _) => t!("lyrics.translation_saved").to_string(),
            TranslationNote::Shown(Origin::Provider { provider, fallback_reason: None }, _) => {
                t!("lyrics.translation_from", source = provider.label()).to_string()
            }
            TranslationNote::Shown(Origin::Provider { provider, fallback_reason: Some(reason) }, _) => {
                t!("lyrics.translated_with", provider = provider.label(), reason = reason).to_string()
            }
            TranslationNote::OffToSaveQuota => t!("lyrics.translation_off").to_string(),
        }
    }
}

/// The liked-songs pseudo playlist is named by the UI so it follows the UI language.
fn playlist_display_name(p: &PlaylistRef) -> std::borrow::Cow<'_, str> {
    if p.uri == "collection" { t!("liked.playlist_name") } else { playlist_name(&p.name) }
}

/// Spotify allows playlists with an empty name: show a placeholder instead of a blank row.
pub(crate) fn playlist_name(name: &str) -> std::borrow::Cow<'_, str> {
    if name.trim().is_empty() { t!("sidebar.untitled_playlist") } else { name.into() }
}

#[derive(PartialEq)]
struct OrderKey {
    tracks_ptr: usize,
    tracks_len: usize,
    query: String,
    sort_mode: SortMode,
    meta_rev: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum SortMode {
    Original,
    Name,
    Artist,
    Album,
    Added,
    Duration,
}

fn fmt_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn fmt_total_duration(d: std::time::Duration) -> String {
    let mins = d.as_secs() / 60;
    if mins >= 60 {
        t!("duration.hours_minutes", h = mins / 60, m = mins % 60).to_string()
    } else {
        t!("duration.minutes", m = mins).to_string()
    }
}

/// Se aplica después de dibujar: los closures de egui ya tienen `self` prestado.
pub(crate) enum RowAction {
    ToggleLike(String),
    AddToPlaylist {
        playlist_uri: String,
        playlist_name: String,
        track_uri: String,
    },
    RemoveFromPlaylist {
        playlist_uri: String,
        playlist_name: String,
        track_uri: String,
    },
}

enum ActionKind {
    Like { uri: String, liked: bool },
    AddToPlaylist {
        playlist_uri: String,
        playlist_name: String,
        track_uri: String,
    },
    RemoveFromPlaylist {
        playlist_uri: String,
        playlist_name: String,
        track_uri: String,
    },
}

struct ActionResult {
    kind: ActionKind,
    result: Result<(), String>,
}

/// `current`: the own playlist (URI, name) the track is listed in, to offer removing it.
fn track_context_menu(
    ui: &mut egui::Ui,
    track_uri: &str,
    liked: bool,
    own_playlists: &[(String, String)],
    current: Option<&(String, String)>,
    out: &mut Vec<RowAction>,
) {
    let label = if liked { t!("liked.menu_remove") } else { t!("liked.menu_add") };
    if ui.button(label).clicked() {
        out.push(RowAction::ToggleLike(track_uri.to_string()));
        ui.close_menu();
    }
    ui.menu_button(t!("menu.add_to_playlist"), |ui| {
        if own_playlists.is_empty() {
            ui.label(egui::RichText::new(t!("menu.no_own_playlists")).weak());
        }
        for (uri, name) in own_playlists {
            if ui.button(name).clicked() {
                out.push(RowAction::AddToPlaylist {
                    playlist_uri: uri.clone(),
                    playlist_name: name.clone(),
                    track_uri: track_uri.to_string(),
                });
                ui.close_menu();
            }
        }
    });
    if let Some((uri, name)) = current {
        if ui.button(t!("menu.remove_from_playlist")).clicked() {
            out.push(RowAction::RemoveFromPlaylist {
                playlist_uri: uri.clone(),
                playlist_name: name.clone(),
                track_uri: track_uri.to_string(),
            });
            ui.close_menu();
        }
    }
}

/// Right-click menu for track rows outside the playlist table (search results, albums,
/// artists); the chosen actions are applied after drawing.
pub(crate) struct TrackMenu<'a> {
    pub own: &'a [(String, String)],
    pub liked: &'a HashSet<String>,
    pub out: Vec<RowAction>,
}

impl TrackMenu<'_> {
    pub fn attach(&mut self, response: &egui::Response, track_uri: &str) {
        response.context_menu(|ui| {
            track_context_menu(ui, track_uri, self.liked.contains(track_uri), self.own, None, &mut self.out);
        });
    }
}

struct App {
    rt: tokio::runtime::Runtime,
    session: librespot_core::session::Session,
    playback: Playback,
    playlists: Vec<PlaylistRef>,
    selected_playlist: Option<usize>,
    tracks: Vec<TrackRef>,
    loaded_playlist_uri: Option<String>,
    tracks_label: String,
    search_query: String,
    sort_mode: SortMode,
    playlist_textures: HashMap<String, egui::TextureHandle>,
    cover_texture: Option<egui::TextureHandle>,
    cover_shown: Option<FileId>,
    /// covers of the next track, downloaded ahead so they are there when it starts
    next_covers: HashMap<(bool, FileId), Option<egui::TextureHandle>>,
    next_covers_checked: std::time::Instant,
    /// no se guarda en `PlaylistRef.owner`: el username crudo hace falta intacto como clave de cache.
    owner_name: Option<Result<String, search::NameError>>,
    lyrics_visible: bool,
    lyrics: Vec<LyricLine>,
    lyrics_track_uri: Option<String>,
    lyrics_status: Option<LyricsStatus>,
    /// fuerza el primer chequeo: sin nada sonando, comparar `None` con `None` nunca dispararía.
    lyrics_needs_refresh: bool,
    lyrics_synced: bool,
    lyrics_source: Option<lyrics::LyricsSource>,
    /// who to credit, for sources that ask for it
    lyrics_credit: Option<lyrics::Credit>,
    lyrics_loading: bool,
    /// lyrics are shown while better timed ones, or another source's, are looked for
    lyrics_improving: bool,
    /// number of the last search, see [`LyricsMsg`]
    lyrics_search: u64,
    /// what each source said, when none had lyrics
    lyrics_miss: lyrics::Miss,
    /// the next search was asked for with the retry button
    lyrics_retry: bool,
    lyrics_tx: UiSender<LyricsMsg>,
    lyrics_rx: std::sync::mpsc::Receiver<LyricsMsg>,
    translations_visible: bool,
    translated_lines: Vec<String>,
    /// translations into several languages that came with the lyrics
    source_translations: Vec<lyrics::SourceTranslation>,
    /// number of the last request, to ignore answers to older ones
    translation_request: u64,
    translation_status: Option<String>,
    translation_needs_refresh: bool,
    translation_loading: bool,
    /// el pedido viene de un clic (toggle, idioma, ajustes): puede gastar cuota aunque sea bajo demanda
    translation_user_requested: bool,
    /// proveedor de respaldo, letra ya en el idioma destino, o traducción apagada para no gastar cuota
    translation_note: Option<TranslationNote>,
    translate_auto: bool,
    translate_provider: translate::Provider,
    translate_fallback: bool,
    /// modo Animado (ver `apply_animation_mode`)
    animations: bool,
    /// "auto", "en" or "es"
    ui_language: &'static str,
    karaoke_words: bool,
    prefer_word_sync: bool,
    /// see `settings::Settings::lyrics_context`
    lyrics_context: u8,
    lyrics_sources: settings_ui::SourcePrefs,
    net: std::sync::Arc<net::Monitor>,
    banner: connection::Banner,
    was_offline: bool,
    /// portada anterior mientras se funde con la nueva (modo Animado)
    cover_large_prev: Option<egui::TextureHandle>,
    /// sube con cada portada nueva; `animate_value` lo persigue para el fundido
    cover_fade_gen: f32,
    translation_tx: UiSender<TranslationMsg>,
    translation_rx: std::sync::mpsc::Receiver<TranslationMsg>,
    translate_lang: String,
    system_volume: SystemVolume,
    pronunciation_visible: bool,
    pronunciation_lines: Pronunciation,
    settings_ui: settings_ui::SettingsUi,
    last_resume_save: std::time::Instant,
    last_resume_saved: Option<resume::ResumeState>,
    order_cache: Option<(OrderKey, Vec<usize>)>,
    liked: HashSet<String>,
    /// fuerza recargar "Me gusta"; no se toca `loaded_playlist_uri` porque resume lo necesita.
    collection_stale: bool,
    action_tx: UiSender<ActionResult>,
    action_rx: std::sync::mpsc::Receiver<ActionResult>,
    search: Option<search_view::SearchState>,
    search_tx: UiSender<search_view::SearchMsg>,
    search_rx: std::sync::mpsc::Receiver<search_view::SearchMsg>,
    search_generation: u64,
    nav: Vec<browse_view::Screen>,
    browse_tx: UiSender<browse_view::BrowseMsg>,
    browse_rx: std::sync::mpsc::Receiver<browse_view::BrowseMsg>,
    browse_next_id: u64,
    toast: Option<(String, std::time::Instant)>,
    ui_scale: f32,
    now_playing_open: bool,
    min_size_sent: Option<egui::Vec2>,
    queue_playlist_uri: Option<String>,
    /// el stream de PipeWire recién existe cuando empieza a sonar algo.
    pending_volume: Option<f64>,
    window_size: Option<[f32; 2]>,
    window_pos: Option<[f32; 2]>,
    window_maximized: bool,
    saved_settings: settings::Settings,
    last_settings_check: std::time::Instant,
    reload_tx: UiSender<(String, Vec<TrackRef>)>,
    reload_rx: std::sync::mpsc::Receiver<(String, Vec<TrackRef>)>,
    table_top_row: Option<usize>,
    scroll_to_row: Option<usize>,
    cover_large_texture: Option<egui::TextureHandle>,
    cover_large_shown: Option<FileId>,
    thumbs: HashMap<FileId, Option<egui::TextureHandle>>,
    /// covers decoded off the UI thread: `(large, file_id, rgba)`
    cover_tx: std::sync::mpsc::Sender<(bool, FileId, Option<(Vec<u8>, u32, u32)>)>,
    cover_rx: std::sync::mpsc::Receiver<(bool, FileId, Option<(Vec<u8>, u32, u32)>)>,
    thumb_tx: std::sync::mpsc::Sender<(FileId, Option<(Vec<u8>, u32, u32)>)>,
    thumb_rx: std::sync::mpsc::Receiver<(FileId, Option<(Vec<u8>, u32, u32)>)>,
    playlists_rx: std::sync::mpsc::Receiver<Vec<PlaylistRef>>,
    last_meta_rev: u64,
    sidebar: sidebar::Sidebar,
    /// how the side panels fit the window this frame
    narrow: overlay::NarrowLayout,
    /// playlist sidebar shown over the lyrics view
    playlists_overlay: bool,
    playlist_dialog: Option<playlist_edit::Dialog>,
    edit_tx: UiSender<playlist_edit::EditMsg>,
    edit_rx: std::sync::mpsc::Receiver<playlist_edit::EditMsg>,
    playlists_tx: UiSender<Vec<PlaylistRef>>,
    track_loader: TrackLoader,
    loaded_tracks_rx: std::sync::mpsc::Receiver<Vec<TrackRef>>,
    /// playlists created or removed here that a refresh may not reflect yet
    local_changes: Vec<(String, Option<PlaylistRef>)>,
}

impl App {
    fn load_tracks(&mut self, playlist_idx: usize) {
        self.nav.clear();
        let uri = self.playlists[playlist_idx].uri.clone();
        let stale = uri == "collection" && self.collection_stale;
        if self.loaded_playlist_uri.as_deref() == Some(uri.as_str()) && !stale {
            return;
        }
        match self.rt.block_on(library::tracks(&self.session, &uri)) {
            Some(tracks) => {
                self.collection_stale = false;
                self.tracks = tracks;
                self.loaded_playlist_uri = Some(uri);
                self.request_pending_tracks();
            }
            None => {
                // not marked as loaded, so opening it again asks for it again
                self.tracks = Vec::new();
                self.loaded_playlist_uri = None;
                self.toast = Some((t!("player.playlist_failed").to_string(), std::time::Instant::now()));
            }
        }
        self.tracks_label = playlist_display_name(&self.playlists[playlist_idx]).to_string();
        self.search_query.clear();
        self.search = None;

        let playlist = self.playlists[playlist_idx].clone();
        self.resolve_owner_name_for(&playlist);
    }

    /// Asks again, in the background, for the tracks that came without metadata.
    fn request_pending_tracks(&self) {
        let pending = self.tracks.iter().filter(|t| t.name.is_empty()).map(|t| t.uri.clone()).collect();
        self.track_loader.request(pending, false);
    }

    fn drain_loaded_tracks(&mut self) {
        while let Ok(loaded) = self.loaded_tracks_rx.try_recv() {
            let mut loaded: HashMap<String, TrackRef> = loaded.into_iter().map(|t| (t.uri.clone(), t)).collect();
            let mut changed = false;
            for track in &mut self.tracks {
                if track.name.is_empty() {
                    if let Some(new) = loaded.get_mut(&track.uri) {
                        *track = TrackRef { added_at: track.added_at.take(), ..new.clone() };
                        changed = true;
                    }
                }
            }
            if changed {
                self.order_cache = None;
            }
        }
    }

    fn resolve_owner_name_for(&mut self, playlist: &PlaylistRef) {
        let raw_owner = playlist.owner.clone();
        let is_self = raw_owner == self.session.username();
        self.owner_name = Some(search::display_name_for(&self.session, self.rt.handle(), &raw_owner, is_self));
    }

    fn playlist_header(&mut self, ui: &mut egui::Ui, p: &PlaylistRef) {
        let width = ui.available_width();
        let (cover_size, title_size, meta_size) = if width > 820.0 {
            (180.0, 34.0, 16.0)
        } else if width > 620.0 {
            (128.0, 26.0, 15.0)
        } else {
            (84.0, 20.0, 14.0)
        };

        ui.horizontal(|ui| {
            if let Some(texture) = self.playlist_textures.get(&p.uri) {
                ui.add(egui::Image::new(texture).max_size(egui::vec2(cover_size, cover_size)).rounding(theme::rounding()));
            } else if p.uri == psst_backend::playlist_order::LIKED_URI {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(cover_size, cover_size), egui::Sense::hover());
                sidebar::paint_liked_cover(ui, rect, theme::rounding().nw);
            } else if let Some(url) = &p.cover_url {
                ui.add(
                    image_cache::image(url)
                        .fit_to_exact_size(egui::vec2(cover_size, cover_size))
                        .rounding(theme::rounding()),
                );
            } else {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(cover_size, cover_size), egui::Sense::hover());
                self.paint_playlist_cover(ui, p, rect, theme::rounding().nw);
            }
            ui.add_space(10.0);
            ui.vertical(|ui| {
                ui.add_space(4.0);
                // sin `.strong()`: el tema lo pinta con el color de fondo y queda ilegible acá.
                ui.label(egui::RichText::new(playlist_display_name(p)).size(title_size));
                if !p.description.is_empty() {
                    ui.label(egui::RichText::new(&p.description).weak().size(meta_size));
                }
                let total: std::time::Duration = self.tracks.iter().map(|t| t.duration).sum();
                let track_count = self.tracks.len();
                let is_self = p.owner == self.session.username();
                let (owner, tooltip) = match &self.owner_name {
                    Some(Ok(name)) => (name.clone(), t!("header.owner_id", id = p.owner).to_string()),
                    other => {
                        let fallback = if is_self { t!("header.owner_you") } else { t!("header.owner_spotify_user") };
                        let reason = match other {
                            Some(Err(e)) => format!("\n{}", t!("header.owner_name_failed", error = e)),
                            _ => String::new(),
                        };
                        (fallback.to_string(), format!("{}{reason}", t!("header.owner_id", id = p.owner)))
                    }
                };
                ui.label(
                    egui::RichText::new(t!(
                        "header.summary",
                        owner = owner,
                        count = track_count,
                        duration = fmt_total_duration(total)
                    ))
                    .weak()
                    .size(meta_size),
                )
                .on_hover_text(tooltip);
            });
        });
        ui.add_space(6.0);
        ui.separator();
    }

    /// Solo las propias: en las de otros la Web API devuelve 403.
    fn own_playlists(&self) -> Vec<(String, String)> {
        let me = self.session.username();
        self.playlists
            .iter()
            .filter(|p| p.uri.starts_with("spotify:playlist:") && p.owner == me)
            .map(|p| (p.uri.clone(), playlist_name(&p.name).into_owned()))
            .collect()
    }

    pub(crate) fn apply_row_action(&mut self, action: RowAction) {
        match action {
            RowAction::ToggleLike(uri) => {
                let liked = !self.liked.contains(&uri);
                if liked {
                    self.liked.insert(uri.clone());
                } else {
                    self.liked.remove(&uri);
                }
                self.spawn_action(ActionKind::Like { uri, liked });
            }
            RowAction::AddToPlaylist { playlist_uri, playlist_name, track_uri } => {
                self.spawn_action(ActionKind::AddToPlaylist { playlist_uri, playlist_name, track_uri });
            }
            RowAction::RemoveFromPlaylist { playlist_uri, playlist_name, track_uri } => {
                self.spawn_action(ActionKind::RemoveFromPlaylist { playlist_uri, playlist_name, track_uri });
            }
        }
    }

    fn spawn_action(&self, kind: ActionKind) {
        let tx = self.action_tx.clone();
        let _ = std::thread::Builder::new().name("webapi-action".into()).spawn(move || {
            let result = match search::webapi_token_if_available() {
                None => Err(t!("toast.no_webapi_token").to_string()),
                Some(token) => match &kind {
                    ActionKind::Like { uri, liked } => actions::set_liked(&token, uri, *liked),
                    ActionKind::AddToPlaylist { playlist_uri, track_uri, .. } => {
                        actions::add_to_playlist(&token, playlist_uri, track_uri)
                    }
                    ActionKind::RemoveFromPlaylist { playlist_uri, track_uri, .. } => {
                        actions::remove_from_playlist(&token, playlist_uri, track_uri)
                    }
                },
            };
            let _ = tx.send(ActionResult { kind, result });
        });
    }

    /// After removing `track_uri` from a playlist: drop it from the loaded list and the count.
    fn track_removed(&mut self, playlist_uri: &str, track_uri: &str) {
        let mut removed = 0;
        if self.loaded_playlist_uri.as_deref() == Some(playlist_uri) {
            let before = self.tracks.len();
            self.tracks.retain(|t| t.uri != track_uri);
            removed = before - self.tracks.len();
            self.order_cache = None;
        }
        if let Some(p) = self.playlists.iter_mut().find(|p| p.uri == playlist_uri) {
            p.track_count = (p.track_count - removed.max(1) as i32).max(0);
            let p = p.clone();
            library::cache_upsert(&self.session.username(), &p);
        }
    }

    /// The loaded playlist as (URI, name) when it is the user's own, for "Remove from this playlist".
    fn loaded_own_playlist(&self) -> Option<(String, String)> {
        let uri = self.loaded_playlist_uri.as_deref()?;
        let p = self.playlists.iter().find(|p| p.uri == uri)?;
        self.is_own_playlist(p).then(|| (p.uri.clone(), playlist_name(&p.name).into_owned()))
    }

    /// Re-reads the playlist list from Spotify a little later, after a change made here.
    fn refresh_playlists_soon(&self) {
        refresh_playlists(&self.rt, self.session.clone(), self.playlists_tx.clone(), &[3, 10, 30]);
    }

    fn sync_backfilled_artists(&mut self) {
        let st = self.playback.status.lock().unwrap();
        if st.meta_rev == self.last_meta_rev {
            return;
        }
        self.last_meta_rev = st.meta_rev;
        let (Some(uri), Some(artist)) = (st.track_uri.clone(), st.artist.clone()) else {
            return;
        };
        let artists = st.artists.clone();
        drop(st);
        if self.lyrics_track_uri.as_ref() == Some(&uri) && self.lyrics.is_empty() && !self.lyrics_loading {
            // they were looked for without knowing the title
            self.lyrics_needs_refresh = true;
            self.lyrics_retry = true;
        }
        for t in self.tracks.iter_mut().filter(|t| t.uri == uri) {
            t.artist = artist.clone();
            t.artists = artists.clone();
        }
    }

    fn volume(&self) -> f64 {
        self.system_volume
            .get()
            .or(self.pending_volume)
            .unwrap_or_else(|| self.playback.status.lock().unwrap().volume)
    }

    fn set_volume(&mut self, volume: f64) {
        let volume = volume.clamp(0.0, 1.0);
        if self.system_volume.set(volume) {
            self.pending_volume = None;
        } else {
            self.playback.set_volume(volume);
            self.pending_volume = Some(volume);
        }
    }

    /// Sin repintado periódico en pausa: la UI se despierta por entrada o por avisos de otros hilos (`UiSender`, player, volumen, tema).
    fn schedule_repaint(&self, ctx: &egui::Context) {
        let (minimized, focused) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.minimized.unwrap_or(false), vp.focused.unwrap_or(true))
        });
        if minimized || !self.playback.status.lock().unwrap().playing {
            return;
        }
        // sin foco (Hyprland no informa otro workspace como minimizada) basta 1 s; con letras se mantiene el ritmo del karaoke
        let karaoke_fast = self.lyrics_visible && self.lyrics_synced && self.karaoke_words && !self.animations;
        let ms = if karaoke_fast {
            // word-by-word highlight in Fast mode: whole words, so ~10 updates a second suffice
            100
        } else if focused || self.lyrics_visible {
            250
        } else {
            1000
        };
        ctx.request_repaint_after(std::time::Duration::from_millis(ms));
    }

    /// `consume_key` evita que un botón con foco reciba también el Espacio.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        let search_id = search_box_id();

        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
            ctx.memory_mut(|m| m.request_focus(search_id));
        }
        if ctx.memory(|m| m.has_focus(search_id)) && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            ctx.memory_mut(|m| m.surrender_focus(search_id));
        }
        // `Equals` es el "+" sin Shift del teclado US.
        let ctrl = |key| ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, key));
        if ctrl(Key::Plus) || ctrl(Key::Equals) {
            self.set_ui_scale(ctx, self.ui_scale + settings::UI_SCALE_STEP);
        }
        if ctrl(Key::Minus) {
            self.set_ui_scale(ctx, self.ui_scale - settings::UI_SCALE_STEP);
        }
        if ctrl(Key::Num0) {
            self.set_ui_scale(ctx, settings::DEFAULT_UI_SCALE);
        }
        if ctrl(Key::R) {
            self.toggle_now_playing();
        }
        if ctrl(Key::B) {
            self.toggle_playlists_compact();
        }
        if ctx.wants_keyboard_input() {
            return;
        }

        if self.settings_ui.open && !self.settings_ui.dragging() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.settings_ui.open = false;
        }

        if !self.nav.is_empty() && ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowLeft)) {
            self.go_back();
        }

        if let Some(search) = &mut self.search {
            let keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5];
            for (key, chip) in keys.into_iter().zip(search_view::Chip::ALL) {
                if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, key)) {
                    search.chip = chip;
                }
            }
        }

        let pressed = |key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        if pressed(Key::Space) {
            self.playback.pause_or_resume();
        }
        if pressed(Key::ArrowLeft) {
            self.playback.seek_relative(-5.0);
        }
        if pressed(Key::ArrowRight) {
            self.playback.seek_relative(5.0);
        }
        if pressed(Key::ArrowUp) {
            self.set_volume(self.volume() + 0.05);
        }
        if pressed(Key::ArrowDown) {
            self.set_volume(self.volume() - 0.05);
        }
        if pressed(Key::N) {
            self.playback.next();
        }
        if pressed(Key::P) {
            self.playback.previous();
        }
    }

    fn drain_actions(&mut self) {
        while let Ok(res) = self.action_rx.try_recv() {
            let msg = match (res.kind, res.result) {
                (ActionKind::Like { liked, .. }, Ok(())) => {
                    self.collection_stale = true;
                    if liked { t!("liked.added") } else { t!("liked.removed") }.to_string()
                }
                (ActionKind::Like { uri, liked }, Err(e)) => {
                    if liked {
                        self.liked.remove(&uri);
                    } else {
                        self.liked.insert(uri);
                    }
                    t!("liked.update_failed", error = e).to_string()
                }
                (ActionKind::AddToPlaylist { playlist_uri, playlist_name, .. }, Ok(())) => {
                    if self.loaded_playlist_uri.as_deref() == Some(playlist_uri.as_str()) {
                        if let Some(idx) = self.playlists.iter().position(|p| p.uri == playlist_uri) {
                            self.loaded_playlist_uri = None;
                            self.load_tracks(idx);
                        }
                    }
                    t!("toast.added_to", name = playlist_name).to_string()
                }
                (ActionKind::AddToPlaylist { playlist_name, .. }, Err(e)) => {
                    t!("toast.add_failed", name = playlist_name, error = e).to_string()
                }
                (ActionKind::RemoveFromPlaylist { playlist_uri, playlist_name, track_uri }, Ok(())) => {
                    self.track_removed(&playlist_uri, &track_uri);
                    t!("toast.removed_from", name = playlist_name).to_string()
                }
                (ActionKind::RemoveFromPlaylist { playlist_name, .. }, Err(e)) => {
                    t!("toast.remove_failed", name = playlist_name, error = e).to_string()
                }
            };
            let msg: String = msg.chars().take(160).collect();
            self.toast = Some((msg, std::time::Instant::now()));
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let duration = std::time::Duration::from_secs(5);
        let alive = self.toast.as_ref().is_some_and(|(_, t)| t.elapsed() < duration);
        // en modo Animado se evalúa en cada frame (también sin toast) para que el próximo entre fundiéndose
        let opacity = if self.animations {
            anim::toggle(ctx, egui::Id::new("toast_fade"), alive, anim::FADE)
        } else if alive {
            1.0
        } else {
            0.0
        };
        if opacity <= 0.0 {
            self.toast = None;
            return;
        }
        let Some((msg, shown_at)) = &self.toast else {
            return;
        };
        if alive {
            // sin repintado periódico, hay que pedir uno para cuando se vence
            ctx.request_repaint_after(duration.saturating_sub(shown_at.elapsed()));
        }
        egui::Area::new(egui::Id::new("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -96.0))
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_opacity(opacity);
                egui::Frame::default()
                    .fill(theme::card_fill())
                    .rounding(theme::rounding())
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.label(msg.as_str());
                    });
            });
    }

    fn update_cover(&mut self, ctx: &egui::Context) {
        let cover = self.playback.status.lock().unwrap().cover;
        if cover == self.cover_shown {
            return;
        }
        self.cover_shown = cover;
        // never the previous track's while this one loads
        self.cover_texture = cover.and_then(|id| self.next_covers.remove(&(false, id))).flatten();
        if let Some(file_id) = cover.filter(|_| self.cover_texture.is_none()) {
            self.fetch_cover(ctx, false, file_id);
        }
    }

    /// Downloads the next track's covers ahead of time.
    fn prepare_next_covers(&mut self, ctx: &egui::Context) {
        if self.next_covers_checked.elapsed() < std::time::Duration::from_secs(2) || self.net.offline() {
            return;
        }
        self.next_covers_checked = std::time::Instant::now();
        let next = self.playback.upcoming().into_iter().next().map(|(_, track)| track);
        let large = next.as_ref().and_then(|t| t.cover_large).filter(|_| self.now_playing_open);
        let small = next.as_ref().and_then(|t| t.cover);
        let wanted: Vec<(bool, FileId)> = small.map(|id| (false, id)).into_iter().chain(large.map(|id| (true, id))).collect();
        self.next_covers.retain(|key, _| wanted.contains(key));
        for key in wanted {
            let shown = if key.0 { self.cover_large_shown } else { self.cover_shown };
            if shown != Some(key.1) && !self.next_covers.contains_key(&key) {
                self.next_covers.insert(key, None);
                self.fetch_cover(ctx, key.0, key.1);
            }
        }
    }

    /// Downloads and decodes on the runtime; `drain_covers` uploads the texture if it is still current.
    fn fetch_cover(&self, ctx: &egui::Context, large: bool, file_id: FileId) {
        let (session, tx, ctx) = (self.session.clone(), self.cover_tx.clone(), ctx.clone());
        self.rt.spawn(async move {
            let result = cover::fetch_cover_rgba_retrying(&session, file_id).await;
            let _ = tx.send((large, file_id, result));
            ctx.request_repaint();
        });
    }

    fn drain_covers(&mut self, ctx: &egui::Context) {
        while let Ok((large, file_id, result)) = self.cover_rx.try_recv() {
            let texture = result.map(|(rgba, w, h)| {
                let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                let (name, options) =
                    if large { ("cover_large", egui::TextureOptions::LINEAR) } else { ("cover", egui::TextureOptions::default()) };
                ctx.load_texture(name, image, options)
            });
            let current = if large { self.cover_large_shown } else { self.cover_shown };
            if current != Some(file_id) {
                if let Some(next) = self.next_covers.get_mut(&(large, file_id)) {
                    *next = texture;
                }
            } else if large {
                self.set_cover_large(texture, None);
            } else if texture.is_some() {
                self.cover_texture = texture;
            }
        }
    }

    /// Shows `texture`, fading from `prev` or from the placeholder in Animated mode.
    fn set_cover_large(&mut self, texture: Option<egui::TextureHandle>, prev: Option<egui::TextureHandle>) {
        if texture.is_none() {
            return;
        }
        self.cover_large_texture = texture;
        if self.animations {
            self.cover_large_prev = prev;
            self.cover_fade_gen += 1.0;
        }
    }

    /// The connection was lost or came back.
    fn watch_connection(&mut self, ctx: &egui::Context) {
        let (reconnecting, playing) = {
            let st = self.playback.status.lock().unwrap();
            (st.notice == Some(Notice::Reconnecting), st.playing)
        };
        if reconnecting {
            self.net.suspect();
        }
        let was_offline = std::mem::replace(&mut self.was_offline, self.net.offline());
        self.banner.update(ctx, self.was_offline || reconnecting);
        if !was_offline || self.was_offline {
            return;
        }
        if reconnecting && playing {
            // try now instead of at the player's next attempt
            self.playback.play();
        }
        if matches!(self.lyrics_status, Some(LyricsStatus::Offline | LyricsStatus::Failed)) {
            self.lyrics_needs_refresh = true;
            self.lyrics_retry = true;
        }
        // covers whose download gave up meanwhile
        self.next_covers.clear();
        if let Some(id) = self.cover_shown.filter(|_| self.cover_texture.is_none()) {
            self.fetch_cover(ctx, false, id);
        }
        if let Some(id) = self.cover_large_shown.filter(|_| self.cover_large_texture.is_none()) {
            self.fetch_cover(ctx, true, id);
        }
    }

    fn current_track_meta(&self) -> Option<lyrics::TrackMeta> {
        let st = self.playback.status.lock().unwrap();
        Some(lyrics::TrackMeta {
            uri: st.track_uri.clone()?,
            title: st.title.clone().unwrap_or_default(),
            artist: st.artists.first().cloned().or_else(|| st.artist.clone()).unwrap_or_default(),
            album: st.album.clone().unwrap_or_default(),
            duration: st.duration,
            isrc: None,
        })
    }

    fn update_lyrics(&mut self) {
        if !self.lyrics_visible {
            return;
        }
        let meta = self.current_track_meta();
        let track_uri = meta.as_ref().map(|m| m.uri.clone());
        let same = track_uri == self.lyrics_track_uri;
        if same && !self.lyrics_needs_refresh {
            return;
        }
        self.lyrics_needs_refresh = false;
        if same && (self.lyrics_loading || !self.lyrics.is_empty()) {
            return;
        }
        self.lyrics_track_uri = track_uri;
        self.lyrics.clear();
        self.pronunciation_lines = Pronunciation::default();
        self.source_translations.clear();
        self.clear_translation();
        self.lyrics_source = None;
        self.lyrics_credit = None;
        self.lyrics_improving = false;
        // whatever is still being looked for is for another track
        self.lyrics_search += 1;
        self.lyrics_miss = lyrics::Miss::default();
        let retry = std::mem::take(&mut self.lyrics_retry);
        let Some(meta) = meta else {
            self.lyrics_loading = false;
            self.lyrics_status = Some(LyricsStatus::NothingPlaying);
            return;
        };
        self.lyrics_loading = true;
        self.lyrics_status = Some(LyricsStatus::Loading);
        let options = lyrics::Search { retry, prefer_words: self.prefer_word_sync, sources: self.lyrics_sources.for_search() };
        self.spawn_lyrics_search(move |session, net, rt, send| {
            let early = |l| send(LyricsFound::lyrics(l, true));
            match rt.block_on(lyrics::fetch_lyrics(session, net, &meta, &options, &early)) {
                Ok(Some(l)) => LyricsFound::lyrics(l, false),
                Ok(None) => LyricsFound::KeepCurrent,
                Err(miss) => LyricsFound::Miss(miss),
            }
        });
    }

    /// Runs `search` in its own thread; it may send a first answer before the one it returns.
    fn spawn_lyrics_search(
        &mut self,
        search: impl FnOnce(&librespot_core::session::Session, &net::Monitor, &tokio::runtime::Handle, &dyn Fn(LyricsFound)) -> LyricsFound + Send + 'static,
    ) {
        self.lyrics_search += 1;
        let number = self.lyrics_search;
        let (session, net, rt, tx) = (self.session.clone(), self.net.clone(), self.rt.handle().clone(), self.lyrics_tx.clone());
        let _ = std::thread::Builder::new().name("lyrics".into()).spawn(move || {
            let send = |found| tx.send(LyricsMsg { search: number, found });
            send(search(&session, &net, &rt, &send));
        });
    }

    /// "Try another source": replaces the lyrics shown with the next source's, for good.
    fn try_other_lyrics(&mut self) {
        let (Some(current), Some(meta)) = (self.lyrics_source, self.current_track_meta()) else { return };
        if self.lyrics_track_uri.as_ref() != Some(&meta.uri) {
            return;
        }
        self.lyrics_improving = true;
        let sources = self.lyrics_sources.for_search();
        self.spawn_lyrics_search(move |session, net, rt, _| match rt.block_on(lyrics::fetch_other(session, net, &meta, current, &sources)) {
            Ok(l) => LyricsFound::lyrics(l, false),
            Err(miss) => LyricsFound::NoOther(miss),
        });
    }

    /// Takes what came from the lyrics thread, if it is for the search in course.
    fn drain_lyrics(&mut self) {
        while let Ok(msg) = self.lyrics_rx.try_recv() {
            if self.lyrics_search != msg.search {
                continue;
            }
            self.lyrics_loading = false;
            self.lyrics_improving = matches!(msg.found, LyricsFound::Lyrics { more: true, .. });
            match msg.found {
                LyricsFound::Lyrics { lyrics: l, pronunciation, .. } => {
                    self.lyrics_source = Some(l.source);
                    self.lyrics_status = if l.instrumental {
                        Some(LyricsStatus::Instrumental)
                    } else if l.lines.is_empty() {
                        Some(LyricsStatus::NotFound)
                    } else {
                        None
                    };
                    self.lyrics_synced = l.synced;
                    self.lyrics_credit = l.credit;
                    self.lyrics = l.lines;
                    self.pronunciation_lines = pronunciation;
                    self.source_translations = l.translations;
                    self.clear_translation();
                    self.translation_needs_refresh = true;
                    self.translation_user_requested = false;
                }
                LyricsFound::KeepCurrent => {}
                LyricsFound::NoOther(miss) => {
                    let text = if miss.offline { t!("lyrics.offline") } else { t!("lyrics.no_other_source") };
                    self.toast = Some((text.to_string(), std::time::Instant::now()));
                }
                LyricsFound::Miss(miss) => {
                    self.lyrics_status = Some(if self.lyrics_sources.for_search().order.is_empty() {
                        LyricsStatus::SourcesOff
                    } else if miss.offline {
                        LyricsStatus::Offline
                    } else if miss.failed() {
                        LyricsStatus::Failed
                    } else {
                        LyricsStatus::NotFound
                    });
                    self.lyrics_miss = if miss.offline { lyrics::Miss::default() } else { miss };
                }
            }
        }
    }

    /// Forgets the translation shown and the one being asked for.
    fn clear_translation(&mut self) {
        self.translation_request += 1;
        self.translation_loading = false;
        self.translated_lines.clear();
        self.translation_status = None;
        self.translation_note = None;
    }

    /// Asks the translation thread for the current lyrics in the chosen language. On demand, a
    /// track change only takes what is free: from the lyrics source, or saved.
    fn update_translation(&mut self) {
        // translating lyrics about to be replaced would spend quota twice
        if !self.translations_visible || !self.translation_needs_refresh || self.lyrics.is_empty() || self.lyrics_improving {
            return;
        }
        self.translation_needs_refresh = false;
        self.clear_translation();
        let Some(uri) = self.lyrics_track_uri.clone() else {
            return;
        };
        self.translation_loading = true;
        let allow_api = self.translate_auto || self.translation_user_requested;
        let options = translate::Options { primary: self.translate_provider, fallback: self.translate_fallback };
        let lines: Vec<String> = self.lyrics.iter().map(|l| l.text.clone()).collect();
        let from_source = self.source_translations.clone();
        let (request, lang, tx) = (self.translation_request, self.translate_lang.clone(), self.translation_tx.clone());
        let _ = std::thread::Builder::new().name("translate".into()).spawn(move || {
            let result = if allow_api {
                translate::translate_lyrics(&uri, &lang, &lines, &from_source, options).map(Some)
            } else {
                Ok(translate::free_translation(&uri, &lang, &lines, &from_source))
            };
            tx.send(TranslationMsg { request, result });
        });
    }

    /// Takes the translation, unless the track, its lyrics or the language changed meanwhile.
    fn drain_translation(&mut self) {
        while let Ok(msg) = self.translation_rx.try_recv() {
            if msg.request != self.translation_request {
                continue;
            }
            self.translation_loading = false;
            match msg.result {
                Ok(Some(t)) => {
                    self.translation_note = Some(TranslationNote::Shown(t.origin, self.translate_lang.clone()));
                    self.translated_lines = t.lines;
                }
                Ok(None) => {
                    self.translations_visible = false;
                    self.translation_note = Some(TranslationNote::OffToSaveQuota);
                }
                Err(e) => self.translation_status = Some(e),
            }
        }
    }

    /// Pronunciation and translation of line `idx`, when they add something.
    fn lyric_extras(&self, ui: &mut egui::Ui, idx: usize, size: f32) {
        let original = &self.lyrics[idx].text;
        let extra = |shown: bool, lines: &'_ [String]| lines.get(idx).filter(|_| shown).and_then(|t| lyrics::shown_extra(original, t)).map(str::to_string);
        if let Some(text) = extra(self.pronunciation_visible, &self.pronunciation_lines.lines) {
            ui.label(egui::RichText::new(text).size(size).weak());
        }
        if let Some(text) = extra(self.translations_visible, &self.translated_lines) {
            ui.label(egui::RichText::new(text).size(size).weak().italics());
        }
    }

    /// Lines on each side of the current one.
    fn context_lines(&self) -> usize {
        match self.lyrics_context {
            0 if self.translations_visible || self.pronunciation_visible => 1,
            0 if self.animations => lyrics_anim::DEFAULT_CONTEXT,
            0 => 1,
            lines => lines as usize,
        }
    }

    /// Synced lyrics in Fast mode: the current line highlighted, with some on each side.
    fn lyrics_synced_view(&self, ui: &mut egui::Ui, footer_height: f32) {
        let position = self.playback.status.lock().unwrap().live_position();
        let current = self.lyrics.iter().rposition(|l| l.start <= position);

        let extra_rows = self.translations_visible as u32 + self.pronunciation_visible as u32;
        let per_line = 56.0 + 20.0 * extra_rows as f32;
        let height = (ui.available_height() - footer_height).max(0.0);
        // as many as asked for, but only what fits
        let fitting = ((height / per_line - 1.0) / 2.0).max(1.0) as usize;
        let range = lyrics::synced_range(self.lyrics.len(), current, self.context_lines().min(fitting));
        let (start, end) = (range.start, range.end);
        let block_height: f32 = self.lyrics[start..end].iter().map(|l| if l.text.is_empty() { 34.0 } else { per_line }).sum();
        ui.add_space((height - block_height).max(0.0) / 2.0);
        ui.vertical_centered(|ui| {
            for (i, line) in self.lyrics[start..end].iter().enumerate() {
                let idx = start + i;
                let is_current = Some(idx) == current;
                if line.text.is_empty() {
                    let pause = egui::RichText::new("♪").size(16.0);
                    ui.label(if is_current { pause.color(theme::accent_color()) } else { pause.weak() });
                    ui.add_space(12.0);
                    continue;
                }
                let text = line.text.as_str();
                let progress = line.progress(position).filter(|_| is_current && self.karaoke_words);
                if let Some(p) = progress {
                    let font = egui::FontId::proportional(32.0);
                    let rest = ui.visuals().text_color();
                    ui.label(karaoke::word_job(text, p.started_chars, font, theme::accent_color(), rest));
                } else if is_current {
                    ui.label(egui::RichText::new(text).size(32.0).color(theme::accent_color()));
                } else {
                    ui.label(egui::RichText::new(text).size(24.0).weak());
                }
                self.lyric_extras(ui, idx, if is_current { 20.0 } else { 16.0 });
                ui.add_space(if is_current { 18.0 } else { 12.0 });
            }
        });
    }

    /// Synced lyrics in Animated mode, see [`lyrics_anim`].
    fn lyrics_animated_view(&self, ui: &mut egui::Ui, footer_height: f32) {
        let (position, playing) = {
            let st = self.playback.status.lock().unwrap();
            (st.live_position(), st.playing)
        };
        let area = ui.available_rect_before_wrap();
        let bottom = (area.max.y - footer_height).max(area.min.y);
        let rect = egui::Rect::from_min_max(area.min, egui::pos2(area.max.x, bottom));
        let view = lyrics_anim::View {
            lines: &self.lyrics,
            pronunciation: self.pronunciation_visible.then_some(self.pronunciation_lines.lines.as_slice()),
            translation: self.translations_visible.then_some(self.translated_lines.as_slice()),
            karaoke: self.karaoke_words,
            // other lyrics for the same track also start on their line
            track: (self.lyrics_track_uri.as_deref(), self.lyrics_source),
            accent: theme::accent_color(),
            context: self.context_lines(),
        };
        view.show(ui, rect, position, playing);
    }

    /// Plain lyrics: complete, scrolled by hand, without a current line.
    fn lyrics_unsynced_view(&self, ui: &mut egui::Ui, footer_height: f32) {
        egui::ScrollArea::vertical()
            .max_height((ui.available_height() - footer_height).max(0.0))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    for (idx, line) in self.lyrics.iter().enumerate() {
                        if line.text.is_empty() {
                            ui.label(egui::RichText::new("♪").size(14.0).weak());
                        } else {
                            ui.label(egui::RichText::new(&line.text).size(22.0));
                        }
                        self.lyric_extras(ui, idx, 16.0);
                        ui.add_space(10.0);
                    }
                });
            });
    }

    fn current_settings(&self) -> settings::Settings {
        let (lyrics_sources, lyrics_sources_off) = lyrics::choices_to_settings(&self.lyrics_sources.choices);
        settings::Settings {
            translate_lang: self.translate_lang.clone(),
            translations_visible: self.translations_visible,
            pronunciation_visible: self.pronunciation_visible,
            ui_scale: self.ui_scale,
            now_playing_panel: self.now_playing_open,
            volume: Some(self.pending_volume.unwrap_or_else(|| self.volume())),
            window_size: self.window_size,
            window_pos: self.window_pos,
            window_maximized: self.window_maximized,
            last_playlist_uri: self.selected_playlist.and_then(|i| self.playlists.get(i)).map(|p| p.uri.clone()),
            theme_source: theme::source().as_setting().to_string(),
            translate_auto: self.translate_auto,
            translate_provider: self.translate_provider.as_setting().to_string(),
            translate_fallback: self.translate_fallback,
            animations: self.animations,
            ui_language: self.ui_language.to_string(),
            karaoke_words: self.karaoke_words,
            prefer_word_sync: self.prefer_word_sync,
            lyrics_context: self.lyrics_context,
            lyrics_sources,
            lyrics_sources_off,
            lyricsplus_url: self.lyrics_sources.lyricsplus_url.clone(),
            playlist_sort: self.sidebar.sort.as_setting().to_string(),
            playlists_compact: self.sidebar.compact,
        }
    }

    fn save_settings(&mut self) {
        let current = self.current_settings();
        settings::save(&current);
        self.saved_settings = current;
    }

    fn persist_ui_state(&mut self, ctx: &egui::Context) {
        // puntos de egui × zoom = unidades lógicas de la ventana (las de `ViewportBuilder`).
        let zoom = ctx.zoom_factor();
        ctx.input(|i| {
            let vp = i.viewport();
            self.window_maximized = vp.maximized.unwrap_or(false);
            if !self.window_maximized && !vp.fullscreen.unwrap_or(false) {
                if let Some(rect) = vp.inner_rect {
                    self.window_size = Some((rect.size() * zoom).into());
                }
                if let Some(rect) = vp.outer_rect {
                    self.window_pos = Some((rect.min.to_vec2() * zoom).into());
                }
            }
        });

        if let Some(volume) = self.pending_volume {
            // el interno vuelve a 1: si no, quedarían los dos volúmenes aplicados.
            if self.system_volume.get().is_some() && self.system_volume.set(volume) {
                self.playback.set_volume(1.0);
                self.pending_volume = None;
            }
        }

        let since = self.last_settings_check.elapsed();
        let interval = std::time::Duration::from_secs(2);
        if self.current_settings() == self.saved_settings {
            return;
        }
        if since < interval {
            // hay algo por guardar: un repintado para cuando toque
            ctx.request_repaint_after(interval - since);
            return;
        }
        self.last_settings_check = std::time::Instant::now();
        self.save_settings();
    }

    fn update_min_window_size(&mut self, ctx: &egui::Context) {
        // Now Playing adds nothing: when it doesn't fit beside the main view it becomes an overlay
        let min = MIN_LAYOUT * self.ui_scale;
        if self.min_size_sent != Some(min) {
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min));
            self.min_size_sent = Some(min);
        }
    }

    fn settings_prefs(&self) -> settings_ui::Prefs {
        settings_ui::Prefs {
            translate_auto: self.translate_auto,
            translate_provider: self.translate_provider,
            translate_fallback: self.translate_fallback,
            animations: self.animations,
            ui_language: self.ui_language,
            karaoke_words: self.karaoke_words,
            prefer_word_sync: self.prefer_word_sync,
            lyrics_context: self.lyrics_context,
        }
    }

    fn apply_settings_outcome(&mut self, ctx: &egui::Context, settings: settings_ui::Outcome) {
        if let Some(prefs) = settings.new_prefs {
            self.translate_auto = prefs.translate_auto;
            self.translate_provider = prefs.translate_provider;
            self.translate_fallback = prefs.translate_fallback;
            self.karaoke_words = prefs.karaoke_words;
            self.prefer_word_sync = prefs.prefer_word_sync;
            self.lyrics_context = prefs.lyrics_context;
            if prefs.animations != self.animations {
                self.animations = prefs.animations;
                apply_animation_mode(ctx, self.animations);
            }
            if prefs.ui_language != self.ui_language {
                self.ui_language = prefs.ui_language;
                settings::apply_ui_language(self.ui_language);
                ctx.request_repaint();
            }
            self.save_settings();
        }
        if let Some(sources) = settings.new_sources {
            let old = std::mem::replace(&mut self.lyrics_sources, sources);
            let new = &self.lyrics_sources;
            let was_on = |s| old.choices.iter().any(|c| c.source == s && c.enabled);
            let moved = |s| s == lyrics::LyricsSource::LyricsPlus && old.lyricsplus_url != new.lyricsplus_url;
            for choice in new.choices.iter().filter(|c| c.enabled && (!was_on(c.source) || moved(c.source))) {
                lyrics::forget_answers(choice.source);
                // looks again if there are no lyrics for the current track
                self.lyrics_needs_refresh = true;
            }
            self.save_settings();
        }
        if let Some(scale) = settings.new_ui_scale {
            self.set_ui_scale(ctx, scale);
        }
        if let Some(source) = settings.new_theme_source {
            theme::set_source(ctx, source);
            self.save_settings();
        }
        if settings.logged_out {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if settings.deepl_changed {
            self.translation_needs_refresh = true;
            self.translation_user_requested = true;
        }
        if settings.user_names_cleared {
            let shown = match self.nav.last() {
                Some(browse_view::Screen::Playlist(p)) => Some(p.clone()),
                _ => self.selected_playlist.and_then(|i| self.playlists.get(i)).cloned(),
            };
            if let Some(playlist) = shown {
                self.resolve_owner_name_for(&playlist);
            }
        }
    }

    /// Settings as a full page in place of the library / lyrics views.
    fn settings_page(&mut self, ctx: &egui::Context) {
        // evaluated every frame in Animated mode so the next opening starts from 0 again
        let shown = if self.animations {
            anim::toggle(ctx, egui::Id::new("settings_page"), self.settings_ui.open, anim::FADE)
        } else {
            1.0
        };
        if !self.settings_ui.open {
            return;
        }
        let (ui_scale, prefs) = (self.ui_scale, self.settings_prefs());
        let outcome = egui::CentralPanel::default()
            .show(ctx, |ui| {
                if shown < 1.0 {
                    ui.set_opacity(shown);
                    ui.add_space((1.0 - shown) * anim::PAGE_SLIDE);
                }
                self.settings_ui.page(ui, ui_scale, prefs, &self.lyrics_sources)
            })
            .inner;
        self.apply_settings_outcome(ctx, outcome);
    }

    fn toggle_lyrics(&mut self) {
        self.lyrics_visible = !self.lyrics_visible;
        if self.lyrics_visible {
            self.lyrics_needs_refresh = true;
        }
    }

    fn toggle_now_playing(&mut self) {
        self.now_playing_open = !self.now_playing_open;
        self.save_settings();
    }

    fn update_cover_large(&mut self, ctx: &egui::Context) {
        if !self.now_playing_open {
            return;
        }
        let cover = self.playback.status.lock().unwrap().cover_large;
        if cover == self.cover_large_shown {
            return;
        }
        self.cover_large_shown = cover;
        let ready = cover.and_then(|id| self.next_covers.remove(&(true, id))).flatten();
        let prev = self.cover_large_texture.take();
        self.cover_large_prev = None;
        match cover {
            Some(_) if ready.is_some() => self.set_cover_large(ready, prev),
            Some(file_id) => self.fetch_cover(ctx, true, file_id),
            None => {}
        }
    }

    /// Side panel when it fits; otherwise an overlay over the main view (see [`overlay`]).
    fn now_playing_panel(&mut self, ctx: &egui::Context, region: egui::Rect) {
        let as_overlay = self.narrow.now_playing_overlay;
        let open = self.now_playing_open && !as_overlay;
        let overlay_open = self.now_playing_open && as_overlay;
        if self.now_playing_open {
            self.drain_thumbnails(ctx);
        }
        let animations = self.animations;
        let close = overlay::show(
            ctx,
            egui::Id::new("now_playing_overlay"),
            overlay_open,
            animations,
            region,
            overlay::Side::Right,
            NOW_PLAYING_OVERLAY_WIDTH,
            |ui| self.now_playing_contents(ui),
        );
        if close {
            self.toggle_now_playing();
        }
        if !open && !animations {
            return;
        }
        let frame = egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(14.0, 10.0));
        let panel = egui::SidePanel::right("now_playing_panel")
            .resizable(true)
            .default_width(320.0)
            .width_range(NOW_PLAYING_MIN_WIDTH..=560.0)
            .frame(frame);
        if animations {
            panel.show_animated(ctx, open, |ui| self.now_playing_contents(ui));
        } else {
            panel.show(ctx, |ui| self.now_playing_contents(ui));
        }
    }

    fn now_playing_contents(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // nada de `.strong()` en este panel: queda invisible con este tema.
            let text = ui.visuals().text_color();
            ui.label(egui::RichText::new(t!("now_playing.title")).size(16.0).color(text));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new(egui::RichText::new("×").size(18.0)).frame(false))
                    .on_hover_text(t!("now_playing.close"))
                    .clicked()
                {
                    self.toggle_now_playing();
                }
            });
        });
        ui.add_space(8.0);
        self.now_playing_content(ui);
    }

    fn now_playing_content(&mut self, ui: &mut egui::Ui) {
        let st = self.playback.status.lock().unwrap().clone();
        let Some(title) = st.title.clone() else {
            ui.add_space(ui.available_height() / 3.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("♪").size(40.0).weak());
                ui.label(egui::RichText::new(t!("now_playing.nothing")).weak());
            });
            return;
        };

        // cover, title and queue header stay put; only the queue scrolls. The cover fills the
        // width up to a share of the panel height, so short windows still leave room for the queue.
        let width = ui.available_width().max(0.0);
        let height = width.min(ui.max_rect().height() * NOW_PLAYING_COVER_MAX_HEIGHT).max(0.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        // when it can't be square, the cover keeps the full width and shows its middle band
        let shown = if width > 0.0 { height / width } else { 1.0 };
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, (1.0 - shown) / 2.0), egui::pos2(1.0, (1.0 + shown) / 2.0));
        let side = rect.height();
        {
            // se anima siempre en modo Animado: así el estado arranca en 0 y el primer cambio también se funde
            let fade = if self.animations {
                let v = anim::value(ui.ctx(), egui::Id::new("cover_fade"), self.cover_fade_gen, anim::COVER);
                (1.0 - (self.cover_fade_gen - v)).clamp(0.0, 1.0)
            } else {
                1.0
            };
            if fade >= 1.0 {
                self.cover_large_prev = None;
            }
            let texture = self.cover_large_texture.as_ref().or(self.cover_texture.as_ref());
            if texture.is_none() || (fade < 1.0 && self.cover_large_prev.is_none()) {
                cover_placeholder(ui, rect, theme::rounding(), side / 4.0);
            }
            if let Some(texture) = texture {
                let shadow = egui::Shadow {
                    offset: egui::vec2(0.0, 6.0),
                    blur: 18.0,
                    spread: 0.0,
                    color: egui::Color32::from_black_alpha(90),
                };
                ui.painter().add(shadow.as_shape(rect, theme::rounding()));
                if let Some(prev) = self.cover_large_prev.as_ref() {
                    egui::Image::new(prev).uv(uv).rounding(theme::rounding()).paint_at(ui, rect);
                }
                egui::Image::new(texture)
                    .uv(uv)
                    .rounding(theme::rounding())
                    .tint(egui::Color32::WHITE.gamma_multiply(fade))
                    .paint_at(ui, rect);
            }
        }
        {
            ui.add_space(14.0);
            let text = ui.visuals().text_color();
            ui.label(egui::RichText::new(shown_title(&title)).size(20.0).color(text));
            if let Some(notice) = st.notice.and_then(notice_text) {
                ui.label(egui::RichText::new(notice).color(ui.visuals().warn_fg_color));
            }
            if !st.artists.is_empty() {
                ui.add_space(2.0);
                if let Some(target) =
                    browse_view::artist_links(ui, &st.artists, &st.artist_uris, |s| egui::RichText::new(s).size(14.0).color(text))
                {
                    self.open_artist(target);
                }
            }
            let album_line = match (&st.album, st.year) {
                (Some(album), Some(year)) => format!("{album} · {year}"),
                (Some(album), None) => album.clone(),
                (None, Some(year)) => year.to_string(),
                (None, None) => String::new(),
            };
            if !album_line.is_empty() {
                ui.add_space(2.0);
                ui.label(egui::RichText::new(album_line).weak());
            }

            ui.add_space(18.0);
            let upcoming = self.playback.upcoming();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(t!("now_playing.up_next")).size(15.0).color(text));
                if !upcoming.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(format!("{}", upcoming.len())).weak().small());
                    });
                }
            });
            ui.add_space(6.0);
            if upcoming.is_empty() {
                ui.label(egui::RichText::new(t!("now_playing.queue_empty")).weak());
                return;
            }
            egui::ScrollArea::vertical().id_salt("now_playing_queue").auto_shrink(false).show(ui, |ui| {
                for (count, track) in &upcoming {
                    match self.queue_row(ui, track) {
                        QueueRowClick::Artist(target) => self.open_artist(target),
                        QueueRowClick::Play => self.playback.skip_ahead(*count),
                        QueueRowClick::None => {}
                    }
                }
            });
        }
    }

    fn queue_row(&mut self, ui: &mut egui::Ui, track: &QueueTrack) -> QueueRowClick {
        const ROW_H: f32 = 52.0;
        const THUMB: f32 = 40.0;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_H), egui::Sense::click());
        if !ui.is_rect_visible(rect) {
            return QueueRowClick::None;
        }
        let hovered = response.hovered();
        let visuals = ui.visuals().clone();
        let painter = ui.painter();
        if hovered {
            painter.rect_filled(rect, theme::rounding() * 0.6, visuals.widgets.hovered.weak_bg_fill);
        }

        let thumb_rect = egui::Rect::from_min_size(
            rect.left_center() + egui::vec2(6.0, -THUMB / 2.0),
            egui::vec2(THUMB, THUMB),
        );
        let thumb_rounding = theme::rounding() * 0.4;
        match track.cover.and_then(|id| self.thumbnail(ui.ctx(), id)) {
            Some(texture) => {
                egui::Image::new(&texture).rounding(thumb_rounding).paint_at(ui, thumb_rect);
            }
            None => {
                ui.painter().rect_filled(thumb_rect, thumb_rounding, visuals.faint_bg_color);
            }
        }
        let painter = ui.painter();
        if hovered {
            painter.rect_filled(thumb_rect, thumb_rounding, egui::Color32::from_black_alpha(140));
            painter.text(
                thumb_rect.center(),
                egui::Align2::CENTER_CENTER,
                "▶",
                egui::FontId::proportional(16.0),
                egui::Color32::WHITE,
            );
        }

        let right = rect.right() - 8.0;
        let dur = (track.duration > std::time::Duration::ZERO).then(|| fmt_duration(track.duration));
        let dur_galley = dur.map(|d| {
            egui::WidgetText::from(egui::RichText::new(d).small())
                .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Small)
        });
        let text_left = thumb_rect.right() + 10.0;
        let text_right = right - dur_galley.as_ref().map_or(0.0, |g| g.size().x + 10.0);
        let text_width = (text_right - text_left).max(10.0);

        let title_color = if hovered { theme::accent_color() } else { visuals.text_color() };
        let title = egui::WidgetText::from(egui::RichText::new(shown_title(&track.title)))
            .into_galley(ui, Some(egui::TextWrapMode::Truncate), text_width, egui::TextStyle::Body);
        let artist_h = ui.text_style_height(&egui::TextStyle::Small);
        let block_h = title.size().y + 2.0 + artist_h;
        let top = rect.center().y - block_h / 2.0;
        let painter = ui.painter();
        painter.galley(egui::pos2(text_left, top), title.clone(), title_color);
        if let Some(g) = dur_galley {
            painter.galley(
                egui::pos2(right - g.size().x, rect.center().y - g.size().y / 2.0),
                g,
                visuals.weak_text_color(),
            );
        }

        let artists_rect = egui::Rect::from_min_size(
            egui::pos2(text_left, top + title.size().y + 2.0),
            egui::vec2(text_width, artist_h),
        );
        let weak = visuals.weak_text_color();
        let artist = browse_view::artist_links_at(ui, artists_rect, &track.artists, &track.artist_uris, |s| {
            egui::RichText::new(s).small().color(weak)
        });
        let clicked = response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
        match artist {
            Some(target) => QueueRowClick::Artist(target),
            None if clicked => QueueRowClick::Play,
            None => QueueRowClick::None,
        }
    }

    fn thumbnail(&mut self, ctx: &egui::Context, file_id: FileId) -> Option<egui::TextureHandle> {
        if let Some(entry) = self.thumbs.get(&file_id) {
            return entry.clone();
        }
        self.thumbs.insert(file_id, None);
        let session = self.session.clone();
        let tx = self.thumb_tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = cover::fetch_cover_rgba_retrying(&session, file_id).await;
            let _ = tx.send((file_id, result));
            ctx.request_repaint();
        });
        None
    }

    fn drain_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok((file_id, result)) = self.thumb_rx.try_recv() {
            let texture = result.map(|(rgba, w, h)| {
                let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                ctx.load_texture(format!("thumb-{file_id:?}"), image, egui::TextureOptions::LINEAR)
            });
            self.thumbs.insert(file_id, texture);
        }
        if self.thumbs.len() > 300 {
            self.thumbs.clear();
        }
    }

    fn set_ui_scale(&mut self, ctx: &egui::Context, scale: f32) {
        let scale = settings::clamp_ui_scale(scale);
        if (scale - self.ui_scale).abs() < f32::EPSILON {
            return;
        }
        self.ui_scale = scale;
        ctx.set_zoom_factor(scale);
        self.save_settings();
    }

    fn maybe_save_resume_state(&mut self, ctx: &egui::Context) {
        let Some(playlist_uri) = self.queue_playlist_uri.clone() else {
            return;
        };
        let st = self.playback.status.lock().unwrap().clone();
        let Some(track_uri) = st.track_uri else {
            return;
        };
        let state = resume::ResumeState {
            playlist_uri,
            track_uri,
            position_ms: st.position.as_millis() as u64,
            queue_behavior: resume::queue_behavior_to_str(st.queue_behavior).to_string(),
        };
        if self.last_resume_saved.as_ref() == Some(&state) {
            return;
        }
        let since = self.last_resume_save.elapsed();
        let interval = std::time::Duration::from_secs(5);
        if since < interval {
            // cambió (ej. se pausó): repintado para guardarlo cuando toque
            ctx.request_repaint_after(interval - since);
            return;
        }
        self.last_resume_save = std::time::Instant::now();
        resume::save(&state);
        self.last_resume_saved = Some(state);
    }

    fn load_playlist_covers(&mut self, ctx: &egui::Context) {
        self.playlist_textures.retain(|uri, _| self.playlists.iter().any(|p| &p.uri == uri));
        for p in &self.playlists {
            let Some(key) = cover::playlist_cover_key(p) else {
                self.playlist_textures.remove(&p.uri);
                continue;
            };
            let name = format!("playlist-{key}");
            if self.playlist_textures.get(&p.uri).is_some_and(|t| t.name() == name) {
                continue;
            }
            if let Some((rgba, w, h)) = cover::cached_playlist_cover(p) {
                let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                let texture = ctx.load_texture(name, image, egui::TextureOptions::default());
                self.playlist_textures.insert(p.uri.clone(), texture);
            }
        }
    }

    fn drain_playlists(&mut self, ctx: &egui::Context) {
        let Ok(playlists) = self.playlists_rx.try_recv() else { return };
        let selected_uri = self.selected_playlist.and_then(|i| self.playlists.get(i)).map(|p| p.uri.clone());
        if let Some(loaded) = &self.loaded_playlist_uri {
            let old_rev = self.playlists.iter().find(|p| &p.uri == loaded).map(|p| p.revision.as_str());
            let new_rev = playlists.iter().find(|p| &p.uri == loaded).map(|p| p.revision.as_str());
            if let (Some(old_rev), Some(new_rev)) = (old_rev, new_rev) {
                if !new_rev.is_empty() && old_rev != new_rev {
                    let (session, tx, uri) = (self.session.clone(), self.reload_tx.clone(), loaded.clone());
                    self.rt.spawn(async move {
                        if let Some(tracks) = library::tracks(&session, &uri).await {
                            tx.send((uri, tracks));
                        }
                    });
                }
            }
        }
        self.playlists = playlists;
        // Spotify's list can lag behind a change made here: keep it until it shows up
        self.local_changes.retain(|(uri, created)| match created {
            Some(p) if !self.playlists.iter().any(|q| &q.uri == uri) => {
                self.playlists.push(p.clone());
                true
            }
            None if self.playlists.iter().any(|q| &q.uri == uri) => {
                self.playlists.retain(|q| &q.uri != uri);
                true
            }
            _ => false,
        });
        self.selected_playlist = selected_uri.and_then(|uri| self.playlists.iter().position(|p| p.uri == uri));
        self.load_playlist_covers(ctx);
    }

    fn drain_reload(&mut self) {
        let Ok((uri, tracks)) = self.reload_rx.try_recv() else { return };
        if self.loaded_playlist_uri.as_deref() != Some(uri.as_str()) || tracks.is_empty() {
            return;
        }
        let top_uri = self
            .table_top_row
            .and_then(|row| self.visible_order().get(row).copied())
            .map(|i| self.tracks[i].uri.clone());
        self.tracks = tracks;
        self.request_pending_tracks();
        self.order_cache = None;
        if let Some(top_uri) = top_uri {
            let order = self.visible_order();
            self.scroll_to_row = order.iter().position(|&i| self.tracks[i].uri == top_uri);
        }
    }

    fn visible_order(&mut self) -> Vec<usize> {
        let key = OrderKey {
            tracks_ptr: self.tracks.as_ptr() as usize,
            tracks_len: self.tracks.len(),
            query: self.search_query.clone(),
            sort_mode: self.sort_mode,
            meta_rev: self.last_meta_rev,
        };
        if let Some((cached_key, order)) = &self.order_cache {
            if *cached_key == key {
                return order.clone();
            }
        }
        let order = self.compute_order();
        self.order_cache = Some((key, order.clone()));
        order
    }

    fn compute_order(&self) -> Vec<usize> {
        let query = self.search_query.to_lowercase();
        let mut order: Vec<usize> = (0..self.tracks.len())
            .filter(|&i| {
                query.is_empty()
                    || self.tracks[i].name.to_lowercase().contains(&query)
                    || self.tracks[i].artist.to_lowercase().contains(&query)
            })
            .collect();
        match self.sort_mode {
            SortMode::Original => {}
            SortMode::Name => order.sort_by_cached_key(|&i| self.tracks[i].name.to_lowercase()),
            SortMode::Artist => order.sort_by_cached_key(|&i| self.tracks[i].artist.to_lowercase()),
            SortMode::Album => order.sort_by_cached_key(|&i| self.tracks[i].album.to_lowercase()),
            SortMode::Added => order.sort_by(|&a, &b| {
                self.tracks[b].added_at.cmp(&self.tracks[a].added_at)
            }),
            SortMode::Duration => order.sort_by_key(|&i| self.tracks[i].duration),
        }
        order
    }

    fn play_playlist_now(&mut self, playlist_idx: usize) {
        self.selected_playlist = Some(playlist_idx);
        self.load_tracks(playlist_idx);
        let order = self.visible_order();
        if order.is_empty() {
            return;
        }
        // in Random the player picks a track not heard yet this cycle
        self.play_from(&order, 0, true);
    }

    /// Plays the visible tracks from `display_pos` (the track picked by hand).
    fn play_ordered(&mut self, order: &[usize], display_pos: usize) {
        self.play_from(order, display_pos, false);
    }

    fn play_from(&mut self, order: &[usize], display_pos: usize, free_start: bool) {
        self.queue_playlist_uri = self.loaded_playlist_uri.clone();
        if let Some(uri) = self.queue_playlist_uri.clone() {
            self.note_playlist_played(&uri);
        }
        let tracks: Vec<QueueTrack> = order.iter().map(|&i| queue_track_from_ref(&self.tracks[i])).collect();
        // what is about to play goes first
        let soon = tracks.iter().skip(display_pos).take(30).filter(|t| t.title.is_empty());
        self.track_loader.request(soon.map(|t| t.uri.clone()).collect(), true);
        let source = QueueSource { playlist: self.queue_playlist_uri.as_deref(), free_start };
        self.playback.load_queue_from(&tracks, display_pos, source);
    }
}

impl eframe::App for App {
    /// El orden de los paneles importa: el primero en cada eje reclama su franja completa.
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        image_cache::begin_frame(ctx);
        self.schedule_repaint(ctx);

        self.handle_shortcuts(ctx);
        self.update_min_window_size(ctx);
        self.persist_ui_state(ctx);

        let polled = self.settings_ui.poll(ctx);
        self.apply_settings_outcome(ctx, polled);

        self.watch_connection(ctx);
        self.update_cover(ctx);
        self.update_cover_large(ctx);
        self.drain_covers(ctx);
        self.prepare_next_covers(ctx);
        self.update_lyrics();
        self.drain_lyrics();
        self.update_translation();
        self.drain_translation();
        self.maybe_save_resume_state(ctx);
        self.drain_actions();
        self.drain_search();
        self.drain_browse();
        self.drain_playlists(ctx);
        self.drain_edits(ctx);
        self.drain_reload();
        self.drain_loaded_tracks();
        self.sync_backfilled_artists();
        self.show_toast(ctx);
        self.playlist_dialog_window(ctx);

        egui::TopBottomPanel::top("search_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            egui::Frame::default()
                .fill(theme::card_fill())
                .rounding(theme::rounding())
                .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("🔍");
                        // se restan ~40 px para el botón de ajustes: con `f32::INFINITY` no queda lugar.
                        let text_width = (ui.available_width() - 40.0).max(50.0);
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .id(search_box_id())
                                .desired_width(text_width)
                                .hint_text(t!("top.search_hint"))
                                .frame(false),
                        );
                        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            self.run_global_search();
                        }
                        if ui.selectable_label(self.settings_ui.open, "⚙").on_hover_text(t!("top.settings")).clicked() {
                            self.settings_ui.open = !self.settings_ui.open;
                        }
                    });
                });
            ui.add_space(6.0);
        });

        // el panel de abajo va primero para ocupar todo el ancho de la ventana.
        let own_playlists = self.own_playlists();
        let accent = theme::accent_color();
        let mut bar_action: Option<RowAction> = None;
        egui::TopBottomPanel::bottom("now_playing").show(ctx, |ui| {
            let st = self.playback.status.lock().unwrap().clone();

            ui.add_space(6.0);

            if let Some(target) = seek_bar(ui, st.position, st.duration) {
                self.playback.seek_to(target);
            }

            ui.add_space(8.0);

            // 3 columnas (la tercera vacía) para centrar de verdad; otro elemento interactivo en esta fila infla la altura del panel y aplasta playlists/tracks.
            let title = st.title.as_deref().map(shown_title).unwrap_or_default();
            let warn = ui.visuals().warn_fg_color;
            let subtitle = match st.notice.and_then(notice_text) {
                Some(notice) => egui::RichText::new(notice).color(warn).small(),
                None => egui::RichText::new(st.artist.clone().unwrap_or_default()).weak().small(),
            };
            ui.columns(3, |columns| {
                columns[0].horizontal(|ui| {
                    if let Some(texture) = &self.cover_texture {
                        ui.add(
                            egui::Image::new(texture)
                                .max_size(egui::vec2(40.0, 40.0))
                                .rounding(theme::rounding() * 0.6),
                        );
                    } else if st.track_uri.is_some() {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
                        cover_placeholder(ui, rect, theme::rounding() * 0.6, 18.0);
                    }
                    // alto fijo: un alto sin acotar en este panel autoajustable ya rompió el layout.
                    let text_w = (ui.available_width() - 84.0).max(40.0);
                    ui.allocate_ui(egui::vec2(text_w, 40.0), |ui| {
                        ui.vertical(|ui| {
                            ui.add_space(2.0);
                            ui.add(egui::Label::new(title).truncate());
                            ui.add(egui::Label::new(subtitle).truncate());
                        });
                    });
                    if let Some(uri) = st.track_uri.as_deref() {
                        let is_liked = self.liked.contains(uri);
                        let heart = if is_liked { accent } else { ui.visuals().weak_text_color() };
                        let bar_btn = egui::vec2(28.0, 24.0);
                        if ui
                            .add(egui::Button::new(egui::RichText::new("♥").color(heart)).min_size(bar_btn))
                            .on_hover_text(if is_liked { t!("liked.remove") } else { t!("liked.add") })
                            .clicked()
                        {
                            bar_action = Some(RowAction::ToggleLike(uri.to_string()));
                        }
                        let mut out = Vec::new();
                        egui::menu::menu_custom_button(ui, egui::Button::new("+").min_size(bar_btn), |ui| {
                            track_context_menu(ui, uri, is_liked, &own_playlists, None, &mut out);
                        });
                        if let Some(action) = out.pop() {
                            bar_action = Some(action);
                        }
                    }
                });

                columns[1].horizontal(|ui| {
                    // `Align::Center` no centra el Frame: el margen sale del ancho de la píldora del frame anterior (converge en 1 frame).
                    let width_id = egui::Id::new("now_playing_pill_width");
                    let remembered_width: f32 = ui.data(|d| d.get_temp(width_id)).unwrap_or(0.0);
                    let offset = ((ui.available_width() - remembered_width) / 2.0).max(0.0);
                    let compact_pill = ui.ctx().screen_rect().width() < 720.0;
                    ui.add_space(offset);

                    let frame_response = egui::Frame::default()
                        .fill(theme::card_fill())
                        .rounding(theme::rounding())
                        .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                // ancho fijo: los glifos (🔀/➡, ▶/⏸) miden distinto y movían el centro de la píldora.
                                let btn_size = egui::vec2(28.0, 24.0);
                                let mode_icon = match st.queue_behavior {
                                    QueueBehavior::Sequential => "➡",
                                    QueueBehavior::Random => "🔀",
                                    QueueBehavior::LoopAll => "🔁",
                                    QueueBehavior::LoopTrack => "🔂",
                                };
                                if ui
                                    .add_sized(btn_size, egui::Button::new(mode_icon))
                                    .on_hover_text(t!("top.play_mode"))
                                    .clicked()
                                {
                                    self.playback.cycle_queue_behavior();
                                }
                                if ui.add_sized(btn_size, egui::Button::new("⏮")).clicked() {
                                    self.playback.previous();
                                }
                                if ui
                                    .add_sized(btn_size, egui::Button::new(if st.playing { "⏸" } else { "▶" }))
                                    .clicked()
                                {
                                    self.playback.pause_or_resume();
                                }
                                if ui.add_sized(btn_size, egui::Button::new("⏭")).clicked() {
                                    self.playback.next();
                                }

                                ui.add_space(16.0);
                                ui.label("🔊");
                                let mut volume = self.volume();
                                if compact_pill {
                                    ui.spacing_mut().slider_width = 60.0;
                                }
                                let slider = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false));
                                let percent = format!("{}%", (volume * 100.0).round() as u32);
                                if slider.on_hover_text(&percent).changed() {
                                    self.set_volume(volume);
                                }
                                if !compact_pill {
                                    ui.add_sized(egui::vec2(34.0, 16.0), egui::Label::new(percent));
                                }
                                ui.add_space(8.0);
                                if ui
                                    .add_sized(btn_size, egui::SelectableLabel::new(self.lyrics_visible, "🎤"))
                                    .on_hover_text(t!("lyrics.toggle_tooltip"))
                                    .clicked()
                                {
                                    self.toggle_lyrics();
                                }
                                if ui
                                    .add_sized(btn_size, egui::SelectableLabel::new(self.now_playing_open, "☰"))
                                    .on_hover_text(t!("now_playing.toggle_tooltip"))
                                    .clicked()
                                {
                                    self.toggle_now_playing();
                                }
                            });
                        });

                    ui.data_mut(|d| d.insert_temp(width_id, frame_response.response.rect.width()));
                });
            });

            ui.add_space(6.0);
        });

        if let Some(action) = bar_action {
            self.apply_row_action(action);
        }

        // what is left between the top and bottom bars: where side panels and overlays go
        let region = ctx.available_rect();
        let sidebar_shown = !self.lyrics_visible && !self.settings_ui.open;
        let screen = ctx.screen_rect().width();
        // the panels' real widths (the user may have widened them), not their minimums
        let now_playing = egui::containers::panel::PanelState::load(ctx, egui::Id::new("now_playing_panel"))
            .map_or(320.0, |state| state.rect.width())
            .max(NOW_PLAYING_MIN_WIDTH);
        let widths = overlay::Widths {
            central: CENTRAL_MIN_WIDTH,
            sidebar: self.sidebar_expanded_width(screen),
            sidebar_compact: sidebar::COMPACT_WIDTH,
            now_playing,
        };
        self.narrow = overlay::NarrowLayout::for_width(screen, &widths, self.now_playing_open, sidebar_shown);

        // antes de cualquier CentralPanel: los paneles laterales tienen que reclamar su franja primero.
        self.now_playing_panel(ctx, region);
        self.playlists_overlay(ctx, region);

        let settings_open = self.settings_ui.open;
        if settings_open || self.lyrics_visible {
            self.banner.show(ctx, self.animations);
        }
        self.settings_page(ctx);
        if settings_open {
            return;
        }

        if self.lyrics_visible {
            egui::CentralPanel::default().show(ctx, |ui| {
                let title = self.playback.status.lock().unwrap().title.clone();
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.playlists_overlay, format!("♫ {}", t!("sidebar.playlists")))
                        .on_hover_text(t!("lyrics.playlists_tooltip"))
                        .clicked()
                    {
                        self.playlists_overlay = !self.playlists_overlay;
                    }
                    ui.add_space(6.0);
                    ui.heading(title.map_or_else(|| t!("lyrics.title").to_string(), |t| shown_title(&t).into_owned()));
                });
                if let Some(source) = self.lyrics_source {
                    let improving = self.lyrics_improving;
                    let mut other = false;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        lyrics_source_line(ui, source, self.lyrics_credit.as_ref());
                        ui.add_space(8.0);
                        let label = if improving { t!("lyrics.searching_other") } else { t!("lyrics.other_source") };
                        let button = egui::Button::new(egui::RichText::new(label).small());
                        other = ui.add_enabled(!improving, button).on_hover_text(t!("lyrics.other_source_tooltip")).clicked();
                    });
                    if other {
                        self.try_other_lyrics();
                    }
                }
                ui.add_space(8.0);

                // no lines yet (e.g. the panel was just opened, before `update_lyrics` ran): show a status, never the views
                let status = self.lyrics_status.or(self.lyrics.is_empty().then_some(LyricsStatus::Loading));
                if let Some(status) = status {
                    if lyrics_status::show(ui, status, &self.lyrics_miss) {
                        self.lyrics_retry = true;
                        self.lyrics_needs_refresh = true;
                    }
                    return;
                }
                let translation = if let Some(msg) = &self.translation_status {
                    Some(t!("lyrics.translation_error", error = msg).to_string())
                } else if self.translations_visible && self.translation_loading {
                    Some(t!("lyrics.translating").to_string())
                } else {
                    // once hidden, only what explains why it was turned off
                    let relevant = |note: &&TranslationNote| self.translations_visible || matches!(note, TranslationNote::OffToSaveQuota);
                    self.translation_note.as_ref().filter(relevant).map(|note| note.text(self.lyrics_source))
                };
                let pronunciation = self.lyrics_source
                    .filter(|_| self.pronunciation_visible && self.pronunciation_lines.from_source)
                    .map(|source| t!("lyrics.pronunciation_from", source = source.label()).to_string());
                let notes: Vec<String> = translation.into_iter().chain(pronunciation).collect();
                if !notes.is_empty() {
                    ui.label(egui::RichText::new(notes.join(" · ")).weak().small());
                }

                let footer_height = 70.0;
                if self.lyrics_synced && self.animations {
                    self.lyrics_animated_view(ui, footer_height);
                } else if self.lyrics_synced {
                    self.lyrics_synced_view(ui, footer_height);
                } else {
                    self.lyrics_unsynced_view(ui, footer_height);
                }

                ui.add_space((ui.available_height() - footer_height).max(0.0));
                ui.separator();
                let width_id = egui::Id::new("lyrics_footer_width");
                let remembered: f32 = ui.data(|d| d.get_temp(width_id)).unwrap_or(0.0);
                let mut settings_changed = false;
                ui.horizontal(|ui| {
                    ui.add_space(((ui.available_width() - remembered) / 2.0).max(0.0));
                    let content_left = ui.cursor().left();
                    // mismo alto en los tres controles: el emoji 🌐 hacía más alto al primero.
                    let footer_btn = egui::vec2(140.0, 26.0);
                    ui.spacing_mut().interact_size.y = footer_btn.y;

                    if ui
                        .add_sized(footer_btn, toggle_button(&t!("lyrics.translate_button"), self.translations_visible, ui))
                        .on_hover_text(t!("lyrics.translate_tooltip"))
                        .clicked()
                    {
                        self.translations_visible = !self.translations_visible;
                        if self.translations_visible {
                            self.translation_needs_refresh = true;
                            self.translation_user_requested = true;
                        }
                        settings_changed = true;
                    }

                    egui::ComboBox::from_id_salt("translate_lang")
                        .width(90.0)
                        .selected_text(translate::language_name(&self.translate_lang))
                        .show_ui(ui, |ui| {
                            for (code, name) in translate::LANGUAGES {
                                if ui.selectable_label(self.translate_lang == *code, *name).clicked()
                                    && self.translate_lang != *code
                                {
                                    self.translate_lang = code.to_string();
                                    self.translation_needs_refresh = true;
                                    self.translation_user_requested = true;
                                    settings_changed = true;
                                }
                            }
                        })
                        .response
                        .on_hover_text(t!("lyrics.language_tooltip"));

                    ui.add_space(8.0);
                    if ui
                        .add_sized(footer_btn, toggle_button(&t!("lyrics.pronunciation_button"), self.pronunciation_visible, ui))
                        .on_hover_text(t!("lyrics.pronunciation_tooltip"))
                        .clicked()
                    {
                        self.pronunciation_visible = !self.pronunciation_visible;
                        settings_changed = true;
                    }
                    ui.data_mut(|d| d.insert_temp(width_id, ui.min_rect().right() - content_left));
                });
                if settings_changed {
                    self.save_settings();
                }
            });
            return;
        }

        self.playlists_sidebar(ctx);
        self.banner.show(ctx, self.animations);

        egui::CentralPanel::default().show(ctx, |ui| {
            if !self.nav.is_empty() {
                if !self.browse_view(ui) {
                    return;
                }
            } else if self.search_active() {
                if !self.search_view(ui) {
                    return;
                }
            } else if let Some(p) = self.selected_playlist.and_then(|i| self.playlists.get(i)).cloned() {
                self.playlist_header(ui, &p);
            } else {
                let label = if self.tracks_label.is_empty() { t!("tracks.heading") } else { self.tracks_label.as_str().into() };
                ui.heading(label.to_string());
            }

            ui.add_space(6.0);

            let order = self.visible_order();

            let width = ui.available_width();
            let show_added = width > 820.0;
            let show_album = width > 620.0;
            let show_artist = width > 420.0;

            use egui_extras::{Column, TableBuilder};

            let accent = theme::accent_color();
            let own = self.own_playlists();
            // only in the playlist itself, not in search or browse results
            let current = if self.nav.is_empty() && !self.search_active() { self.loaded_own_playlist() } else { None };
            let mut pending: Vec<RowAction> = Vec::new();

            // anchos fijos y no `Column::auto()`: auto mide solo las filas visibles y las columnas saltaban.
            let side_col = (width * 0.24).clamp(90.0, 240.0);
            let mut table = TableBuilder::new(ui)
                .striped(true)
                .sense(egui::Sense::click())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::remainder().at_least(120.0).clip(true));
            if show_artist {
                table = table.column(Column::exact(side_col).clip(true));
            }
            if show_album {
                table = table.column(Column::exact(side_col).clip(true));
            }
            if show_added {
                table = table.column(Column::exact(88.0));
            }
            table = table.column(Column::exact(52.0)).column(Column::exact(28.0));
            if let Some(row) = self.scroll_to_row.take() {
                table = table.scroll_to_row(row, Some(egui::Align::TOP));
            }
            let mut top_row: Option<usize> = None;

            let mut clicked = None;
            let mut open_artist: Option<browse_view::ArtistTarget> = None;
            table
                .header(22.0, |mut header| {
                    header.col(|ui| {
                        if ui.selectable_label(self.sort_mode == SortMode::Name, t!("tracks.col_title")).clicked() {
                            self.sort_mode = SortMode::Name;
                        }
                    });
                    if show_artist {
                        header.col(|ui| {
                            if ui.selectable_label(self.sort_mode == SortMode::Artist, t!("tracks.col_artist")).clicked() {
                                self.sort_mode = SortMode::Artist;
                            }
                        });
                    }
                    if show_album {
                        header.col(|ui| {
                            if ui.selectable_label(self.sort_mode == SortMode::Album, t!("tracks.col_album")).clicked() {
                                self.sort_mode = SortMode::Album;
                            }
                        });
                    }
                    if show_added {
                        header.col(|ui| {
                            if ui.selectable_label(self.sort_mode == SortMode::Added, t!("tracks.col_added")).clicked() {
                                self.sort_mode = SortMode::Added;
                            }
                        });
                    }
                    header.col(|ui| {
                        if ui.selectable_label(self.sort_mode == SortMode::Duration, "⏱").clicked() {
                            self.sort_mode = SortMode::Duration;
                        }
                    });
                    header.col(|_ui| {});
                })
                .body(|body| {
                    body.rows(22.0, order.len(), |mut row| {
                        let display_pos = row.index();
                        top_row = Some(top_row.map_or(display_pos, |r| r.min(display_pos)));
                        let t = &self.tracks[order[display_pos]];
                        let is_liked = self.liked.contains(&t.uri);
                        let mut heart_clicked = false;
                        let mut cells: Vec<egui::Response> = Vec::new();

                        let (_, r) = row.col(|ui| {
                            if show_artist {
                                ui.add(egui::Label::new(shown_title(&t.name)).truncate());
                            } else {
                                let text = if t.artist.is_empty() {
                                    shown_title(&t.name).into_owned()
                                } else {
                                    format!("{} — {}", t.name, t.artist)
                                };
                                ui.add(egui::Label::new(text).truncate());
                            }
                        });
                        cells.push(r);
                        if show_artist {
                            let (_, r) = row.col(|ui| {
                                if let Some(target) =
                                    browse_view::artist_links(ui, &t.artists, &t.artist_uris, |s| egui::RichText::new(s).weak())
                                {
                                    open_artist = Some(target);
                                }
                            });
                            cells.push(r);
                        }
                        if show_album {
                            let (_, r) = row.col(|ui| {
                                ui.add(egui::Label::new(egui::RichText::new(&t.album).weak()).truncate());
                            });
                            cells.push(r);
                        }
                        if show_added {
                            let (_, r) = row.col(|ui| {
                                ui.label(egui::RichText::new(t.added_at.as_deref().unwrap_or("—")).weak());
                            });
                            cells.push(r);
                        }
                        let (_, r) = row.col(|ui| {
                            ui.label(egui::RichText::new(fmt_duration(t.duration)).weak());
                        });
                        cells.push(r);

                        let (_, r) = row.col(|ui| {
                            let color = if is_liked { accent } else { accent.gamma_multiply(0.25) };
                            let heart = ui.add(
                                egui::Label::new(egui::RichText::new("♥").color(color)).sense(egui::Sense::click()),
                            );
                            if heart.clicked() {
                                pending.push(RowAction::ToggleLike(t.uri.clone()));
                                heart_clicked = true;
                            }
                        });
                        cells.push(r);

                        for r in cells {
                            r.context_menu(|ui| track_context_menu(ui, &t.uri, is_liked, &own, current.as_ref(), &mut pending));
                        }
                        if row.response().clicked() && !heart_clicked && open_artist.is_none() {
                            clicked = Some(display_pos);
                        }
                    });
                });
            self.table_top_row = top_row;
            if let Some(target) = open_artist {
                self.open_artist(target);
            } else if let Some(display_pos) = clicked {
                self.play_ordered(&order, display_pos);
            }
            for action in pending {
                self.apply_row_action(action);
            }
        });
    }
}

/// El `File` devuelto tiene que vivir mientras dure el programa: al cerrarse se suelta el lock.
fn acquire_single_instance_lock() -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;

    let dir = format!("{}/.cache/psst-tui", std::env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(format!("{dir}/psst-egui.lock"))
        .ok()?;

    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (result == 0).then_some(file)
}

fn build_app(ctx: &egui::Context) -> App {
    println!("Connecting (library and audio)...");
    let audio = std::thread::Builder::new().name("audio-connect".into()).spawn(Playback::connect).expect("could not spawn the audio-connect thread");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("library-rt")
        .build()
        .unwrap();
    let session = rt.block_on(library::connect());
    let cached = library::cached_playlists(&session.username());
    let from_cache = cached.is_some();
    let (playlists, liked) = match cached {
        Some(list) => (Some(list), rt.block_on(library::liked_uri_set(&session))),
        None => rt.block_on(async {
            let (list, liked) = tokio::join!(library::refresh_playlists(&session), library::liked_uri_set(&session));
            if let Some(list) = &list {
                cover::store_playlist_covers(&session, list).await;
            }
            (list, liked)
        }),
    };
    let fresh = playlists.is_some() && !from_cache;
    let playlists = playlists.unwrap_or_else(|| vec![library::liked_playlist(session.username())]);
    let playback = audio
        .join()
        .unwrap_or_else(|p| panic!("audio: {}", panic_message(p.as_ref())));
    mpris::spawn(playback.clone(), session.clone());
    rt.spawn(library::backfill_artists_loop(session.clone(), playback.clone()));

    let (loaded_tracks_tx, loaded_tracks_rx) = std::sync::mpsc::channel();
    let loaded_tracks_tx = UiSender::new(loaded_tracks_tx, ctx);
    let track_loader = {
        let _guard = rt.enter();
        TrackLoader::spawn(session.clone(), playback.clone(), move |tracks| {
            loaded_tracks_tx.send(tracks);
        })
    };

    let net = net::Monitor::new({
        let ctx = ctx.clone();
        move || ctx.request_repaint()
    });
    rt.spawn(net.clone().run());

    let (action_tx, action_rx) = std::sync::mpsc::channel();
    let action_tx = UiSender::new(action_tx, ctx);
    let (thumb_tx, thumb_rx) = std::sync::mpsc::channel();
    let (cover_tx, cover_rx) = std::sync::mpsc::channel();
    let (search_tx, search_rx) = std::sync::mpsc::channel();
    let search_tx = UiSender::new(search_tx, ctx);
    let (browse_tx, browse_rx) = std::sync::mpsc::channel();
    let browse_tx = UiSender::new(browse_tx, ctx);
    let (playlists_tx, playlists_rx) = std::sync::mpsc::channel();
    let playlists_tx = UiSender::new(playlists_tx, ctx);
    let (reload_tx, reload_rx) = std::sync::mpsc::channel();
    let reload_tx = UiSender::new(reload_tx, ctx);
    let (lyrics_tx, lyrics_rx) = std::sync::mpsc::channel();
    let lyrics_tx = UiSender::new(lyrics_tx, ctx);
    let (translation_tx, translation_rx) = std::sync::mpsc::channel();
    let translation_tx = UiSender::new(translation_tx, ctx);
    let (edit_tx, edit_rx) = std::sync::mpsc::channel();
    let edit_tx = UiSender::new(edit_tx, ctx);
    let saved_settings = settings::load();
    let mut app = App {
        rt,
        session,
        playback,
        playlists,
        selected_playlist: None,
        tracks: Vec::new(),
        loaded_playlist_uri: None,
        tracks_label: String::new(),
        search_query: String::new(),
        sort_mode: SortMode::Original,
        playlist_textures: HashMap::new(),
        cover_texture: None,
        cover_shown: None,
        next_covers: HashMap::new(),
        next_covers_checked: std::time::Instant::now(),
        owner_name: None,
        lyrics_visible: false,
        lyrics: Vec::new(),
        lyrics_track_uri: None,
        lyrics_status: None,
        lyrics_needs_refresh: false,
        lyrics_synced: true,
        lyrics_source: None,
        lyrics_credit: None,
        lyrics_loading: false,
        lyrics_improving: false,
        lyrics_search: 0,
        lyrics_miss: lyrics::Miss::default(),
        lyrics_retry: false,
        lyrics_tx,
        lyrics_rx,
        translations_visible: saved_settings.translations_visible,
        translated_lines: Vec::new(),
        source_translations: Vec::new(),
        translation_request: 0,
        translation_status: None,
        translation_needs_refresh: false,
        translation_loading: false,
        translation_user_requested: false,
        translation_note: None,
        translate_auto: saved_settings.translate_auto,
        translate_provider: translate::Provider::from_setting(&saved_settings.translate_provider),
        translate_fallback: saved_settings.translate_fallback,
        animations: saved_settings.animations,
        ui_language: settings_ui::ui_language_option(&saved_settings.ui_language),
        karaoke_words: saved_settings.karaoke_words,
        prefer_word_sync: saved_settings.prefer_word_sync,
        lyrics_context: saved_settings.lyrics_context.min(settings_ui::MAX_LYRICS_CONTEXT),
        lyrics_sources: settings_ui::SourcePrefs {
            choices: lyrics::choices_from_settings(&saved_settings.lyrics_sources, &saved_settings.lyrics_sources_off),
            lyricsplus_url: saved_settings.lyricsplus_url.clone(),
        },
        net,
        banner: connection::Banner::default(),
        was_offline: false,
        cover_large_prev: None,
        cover_fade_gen: 0.0,
        translation_tx,
        translation_rx,
        translate_lang: saved_settings.translate_lang.clone(),
        system_volume: SystemVolume::spawn("psst-egui"),
        pronunciation_visible: saved_settings.pronunciation_visible,
        pronunciation_lines: Pronunciation::default(),
        settings_ui: settings_ui::SettingsUi::new(),
        last_resume_save: std::time::Instant::now(),
        last_resume_saved: None,
        order_cache: None,
        liked,
        collection_stale: false,
        action_tx,
        action_rx,
        toast: None,
        search: None,
        search_tx,
        search_rx,
        search_generation: 0,
        nav: Vec::new(),
        browse_tx,
        browse_rx,
        browse_next_id: 0,
        last_meta_rev: 0,
        ui_scale: settings::clamp_ui_scale(saved_settings.ui_scale),
        now_playing_open: saved_settings.now_playing_panel,
        min_size_sent: None,
        queue_playlist_uri: None,
        pending_volume: None,
        window_size: saved_settings.window_size,
        window_pos: saved_settings.window_pos,
        window_maximized: saved_settings.window_maximized,
        saved_settings: saved_settings.clone(),
        last_settings_check: std::time::Instant::now(),
        cover_large_texture: None,
        cover_large_shown: None,
        thumbs: HashMap::new(),
        cover_tx,
        cover_rx,
        thumb_tx,
        thumb_rx,
        playlists_rx,
        reload_tx,
        reload_rx,
        table_top_row: None,
        scroll_to_row: None,
        sidebar: sidebar::Sidebar::load(&saved_settings.playlist_sort, saved_settings.playlists_compact),
        narrow: overlay::NarrowLayout::default(),
        playlists_overlay: false,
        playlist_dialog: None,
        edit_tx,
        edit_rx,
        playlists_tx: playlists_tx.clone(),
        local_changes: Vec::new(),
        track_loader,
        loaded_tracks_rx,
    };

    let repaint = {
        let ctx = ctx.clone();
        move || ctx.request_repaint()
    };
    app.playback.set_notifier(std::sync::Arc::new(repaint.clone()));
    app.system_volume.set_notifier(std::sync::Arc::new(repaint));

    if let Some(volume) = saved_settings.volume {
        app.playback.set_volume(volume);
        app.pending_volume = Some(volume);
    }

    // for testing: starts without opening a playlist or restoring the queue
    let idle = std::env::var_os("PSST_NO_RESUME").is_some();
    let resumed = !idle && resume::load().is_some_and(|state| {
        let Some(playlist_idx) = app.playlists.iter().position(|p| p.uri == state.playlist_uri) else {
            return false;
        };
        app.selected_playlist = Some(playlist_idx);
        app.load_tracks(playlist_idx);

        let Some(track_idx) = app.tracks.iter().position(|t| t.uri == state.track_uri) else {
            return false;
        };
        let order = app.visible_order();
        let Some(display_pos) = order.iter().position(|&i| i == track_idx) else {
            return false;
        };

        // silenciado: `load_queue` arranca a sonar desde 0:00 antes del seek y la pausa.
        let real_volume = app.playback.status.lock().unwrap().volume;
        app.playback.set_volume(0.0);

        app.play_ordered(&order, display_pos);

        // psst-core trata un `Pause` antes de que arranque la pista como `Stop`.
        for _ in 0..50 {
            if app.playback.status.lock().unwrap().track_uri.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        let target = std::time::Duration::from_millis(state.position_ms);
        app.playback.seek(target);

        // una pausa en medio del seek lo corta: se espera a que se aplique.
        for _ in 0..50 {
            let pos = app.playback.status.lock().unwrap().position;
            if pos.as_millis().abs_diff(target.as_millis()) < 1500 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        app.playback
            .set_queue_behavior(resume::queue_behavior_from_str(&state.queue_behavior));
        app.playback.pause();
        app.playback.set_volume(real_volume);
        true
    });

    let last_idx = saved_settings
        .last_playlist_uri
        .as_deref()
        .filter(|_| !idle)
        .and_then(|uri| app.playlists.iter().position(|p| p.uri == uri));
    if let Some(idx) = last_idx {
        app.selected_playlist = Some(idx);
        app.load_tracks(idx);
    } else if !idle && !resumed && !app.playlists.is_empty() {
        app.selected_playlist = Some(0);
        app.load_tracks(0);
    }

    apply_animation_mode(ctx, app.animations);
    app.load_playlist_covers(ctx);

    if from_cache {
        refresh_playlists(&app.rt, app.session.clone(), playlists_tx, &[0, 5, 15, 30]);
    } else if !fresh {
        refresh_playlists(&app.rt, app.session.clone(), playlists_tx, &[5, 15, 30]);
    }
    app
}

/// Arrastrar salta recién al soltar: un seek por frame rebusca el stream decenas de veces por segundo.
fn seek_bar(ui: &mut egui::Ui, position: std::time::Duration, duration: std::time::Duration) -> Option<std::time::Duration> {
    let total = duration.as_secs_f32();
    let label_width = 44.0;
    let height = 16.0;
    let mut target = None;

    ui.horizontal(|ui| {
        // ancho fijo para los tiempos: si no, la barra cambia de largo
        // cuando el texto pasa de "9:59" a "10:00".
        let elapsed_rect = ui.allocate_exact_size(egui::vec2(label_width, height), egui::Sense::hover()).0;
        let bar_width = (ui.available_width() - label_width - ui.spacing().item_spacing.x).max(40.0);
        let (rect, response) = ui.allocate_exact_size(egui::vec2(bar_width, height), egui::Sense::click_and_drag());
        let total_rect = ui.allocate_exact_size(egui::vec2(label_width, height), egui::Sense::hover()).0;

        let enabled = total > 0.0;
        let pointer_ratio = || {
            response
                .interact_pointer_pos()
                .map(|p| ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0))
        };
        let dragging = enabled && response.dragged();
        let mut ratio = if enabled { (position.as_secs_f32() / total).clamp(0.0, 1.0) } else { 0.0 };
        if dragging {
            if let Some(r) = pointer_ratio() {
                ratio = r;
            }
        }
        if enabled && (response.clicked() || response.drag_stopped()) {
            if let Some(r) = pointer_ratio() {
                target = Some(std::time::Duration::from_secs_f32(r * total));
                ratio = r;
            }
        }

        let visuals = ui.visuals();
        let painter = ui.painter();
        let track = egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), 4.0));
        painter.rect_filled(track, 2.0, visuals.widgets.inactive.bg_fill);
        let mut filled = track;
        filled.set_right(track.left() + track.width() * ratio);
        painter.rect_filled(filled, 2.0, theme::accent_color());
        if enabled && (response.hovered() || dragging) {
            painter.circle_filled(egui::pos2(filled.right(), track.center().y), 6.0, visuals.text_color());
        }

        let shown = if enabled { std::time::Duration::from_secs_f32(ratio * total) } else { std::time::Duration::ZERO };
        let font = egui::TextStyle::Small.resolve(ui.style());
        let color = visuals.weak_text_color();
        painter.text(elapsed_rect.right_center(), egui::Align2::RIGHT_CENTER, fmt_duration(shown), font.clone(), color);
        painter.text(total_rect.left_center(), egui::Align2::LEFT_CENTER, fmt_duration(duration), font, color);

        if enabled {
            response.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
    });
    target
}

const MIN_LAYOUT: egui::Vec2 = egui::vec2(560.0, 440.0);
const NOW_PLAYING_MIN_WIDTH: f32 = 260.0;
/// Now Playing as an overlay, when it doesn't fit as a side panel
const NOW_PLAYING_OVERLAY_WIDTH: f32 = 340.0;
/// narrowest the main view (tracks, lyrics) may get before side panels give way
const CENTRAL_MIN_WIDTH: f32 = MIN_LAYOUT.x - sidebar::MIN_WIDTH;
/// largest share of the Now Playing panel height the cover may take
const NOW_PLAYING_COVER_MAX_HEIGHT: f32 = 0.4;

enum QueueRowClick {
    None,
    Play,
    Artist(browse_view::ArtistTarget),
}

/// Fast: no transitions (`animation_time = 0`). Animated: `anim::PANEL` for egui's built-in transitions.
fn apply_animation_mode(ctx: &egui::Context, animations: bool) {
    let time = if animations { anim::PANEL } else { 0.0 };
    ctx.style_mut(|style| style.animation_time = time);
}

pub(crate) struct UiSender<T> {
    tx: std::sync::mpsc::Sender<T>,
    ctx: egui::Context,
}

// a mano: `derive` le pediría `T: Clone`, que no hace falta
impl<T> Clone for UiSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
        }
    }
}

impl<T> UiSender<T> {
    fn new(tx: std::sync::mpsc::Sender<T>, ctx: &egui::Context) -> Self {
        Self { tx, ctx: ctx.clone() }
    }

    pub(crate) fn send(&self, msg: T) {
        let _ = self.tx.send(msg);
        self.ctx.request_repaint();
    }
}

fn refresh_playlists(
    rt: &tokio::runtime::Runtime,
    session: librespot_core::session::Session,
    tx: UiSender<Vec<PlaylistRef>>,
    waits: &'static [u64],
) {
    rt.spawn(async move {
        for &wait in waits {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            if let Some(playlists) = library::refresh_playlists(&session).await {
                cover::store_playlist_covers(&session, &playlists).await;
                tx.send(playlists);
                return;
            }
        }
        log::warn!("playlists: refresh failed; keeping the previous list");
    });
}

fn queue_track_from_ref(t: &TrackRef) -> QueueTrack {
    QueueTrack::from(t)
}

/// Title of a track, or "loading…" until its metadata arrives.
fn shown_title(title: &str) -> std::borrow::Cow<'_, str> {
    if title.is_empty() { t!("player.loading_track") } else { title.into() }
}

/// The connection has its own place, see [`connection::Banner`].
fn notice_text(notice: Notice) -> Option<String> {
    match notice {
        Notice::Reconnecting => None,
        Notice::AudioOutput => Some(t!("player.audio_output").to_string()),
        Notice::Unplayable => Some(t!("player.unplayable").to_string()),
    }
}

/// For a track without a cover, or until it arrives.
fn cover_placeholder(ui: &egui::Ui, rect: egui::Rect, rounding: egui::Rounding, note: f32) {
    ui.painter().rect_filled(rect, rounding, ui.visuals().faint_bg_color);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "♪", egui::FontId::proportional(note), ui.visuals().weak_text_color());
}

fn track_ref_from_hit(h: &search::TrackHit) -> TrackRef {
    // sin el artista en el nombre: la lista ya arma "artista — nombre".
    TrackRef {
        name: h.name.clone(),
        uri: h.uri.clone(),
        duration: h.duration,
        artist: h.artist.clone(),
        artists: h.artists.clone(),
        artist_uris: h.artist_uris.clone(),
        album: h.album.clone(),
        year: h.year,
        cover: None,
        cover_large: None,
        added_at: None,
    }
}

struct FpsStats {
    window_start: std::time::Instant,
    last_frame: Option<std::time::Instant>,
    frames: u32,
    update_total: std::time::Duration,
    update_max: std::time::Duration,
    gap_max: std::time::Duration,
}

/// `PSST_DEBUG_FPS=1`: about once a second, prints frames drawn, the longest gap between
/// two frames (a stutter shows up there) and the CPU time spent in `update`.
fn debug_fps(update_time: std::time::Duration) {
    static STATS: std::sync::OnceLock<Option<std::sync::Mutex<FpsStats>>> = std::sync::OnceLock::new();
    let Some(stats) = STATS.get_or_init(|| {
        std::env::var("PSST_DEBUG_FPS").is_ok_and(|v| v == "1").then(|| {
            std::sync::Mutex::new(FpsStats {
                window_start: std::time::Instant::now(),
                last_frame: None,
                frames: 0,
                update_total: std::time::Duration::ZERO,
                update_max: std::time::Duration::ZERO,
                gap_max: std::time::Duration::ZERO,
            })
        })
    }) else {
        return;
    };
    let mut s = stats.lock().unwrap();
    let now = std::time::Instant::now();
    if let Some(last) = s.last_frame {
        s.gap_max = s.gap_max.max(now - last);
    }
    s.last_frame = Some(now);
    s.frames += 1;
    s.update_total += update_time;
    s.update_max = s.update_max.max(update_time);
    let elapsed = now - s.window_start;
    if elapsed >= std::time::Duration::from_secs(1) {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        eprintln!(
            "fps: {:5.1} ({} frames in {:.1} s) | max gap {:6.1} ms | update avg {:.2} ms, max {:.2} ms",
            s.frames as f64 / elapsed.as_secs_f64(),
            s.frames,
            elapsed.as_secs_f64(),
            ms(s.gap_max),
            ms(s.update_total) / s.frames as f64,
            ms(s.update_max),
        );
        s.window_start = now;
        s.frames = 0;
        s.update_total = std::time::Duration::ZERO;
        s.update_max = std::time::Duration::ZERO;
        s.gap_max = std::time::Duration::ZERO;
    }
}

fn debug_repaint(ctx: &egui::Context) {
    static START: std::sync::OnceLock<Option<std::time::Instant>> = std::sync::OnceLock::new();
    let Some(start) = START.get_or_init(|| {
        std::env::var("PSST_DEBUG_REPAINT")
            .is_ok_and(|v| v == "1")
            .then(std::time::Instant::now)
    }) else {
        return;
    };
    let causes = ctx.repaint_causes();
    let t = start.elapsed().as_secs_f64();
    if causes.is_empty() {
        eprintln!("[{t:9.3}s] frame — input (mouse/keyboard/window)");
    } else {
        let list: Vec<String> = causes.iter().map(|c| format!("{c:?}")).collect();
        eprintln!("[{t:9.3}s] frame — {}", list.join(", "));
    }
}

fn search_box_id() -> egui::Id {
    egui::Id::new("search_box")
}

fn toggle_button(text: &str, on: bool, ui: &egui::Ui) -> egui::Button<'static> {
    let label = if on {
        egui::RichText::new(text).color(ui.visuals().selection.stroke.color)
    } else {
        egui::RichText::new(text)
    };
    egui::Button::new(label).selected(on)
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| t!("common.unknown_error").to_string())
}

enum Startup {
    NeedLogin,
    Status(String),
    LoginUrl(String),
    Failed(String),
    Ready(Box<App>),
}

enum StartupCmd {
    Login,
    Retry,
    Relogin,
}

fn startup_thread(ctx: egui::Context, tx: std::sync::mpsc::Sender<Startup>, cmd_rx: std::sync::mpsc::Receiver<StartupCmd>) {
    let send = |m: Startup| {
        let _ = tx.send(m);
        ctx.request_repaint();
    };
    loop {
        if !login::has_credentials() {
            send(Startup::NeedLogin);
            match cmd_rx.recv() {
                Ok(StartupCmd::Login | StartupCmd::Relogin | StartupCmd::Retry) => {}
                Err(_) => return,
            }
            send(Startup::Status(t!("login.complete_in_browser").to_string()));
            let pending = login::PendingLogin::begin();
            send(Startup::LoginUrl(pending.url.clone()));
            let _ = open::that(&pending.url);
            if let Err(e) = pending.finish() {
                send(Startup::Failed(e));
                match cmd_rx.recv() {
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        }

        let status = if library::has_cached_credentials() {
            t!("common.connecting")
        } else {
            t!("login.authorize_library")
        };
        send(Startup::Status(status.to_string()));
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_app(&ctx)));
        match built {
            Ok(app) => {
                send(Startup::Ready(Box::new(app)));
                return;
            }
            Err(payload) => {
                send(Startup::Failed(panic_message(payload.as_ref())));
                match cmd_rx.recv() {
                    Ok(StartupCmd::Relogin) => login::logout(),
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        }
    }
}

struct Shell {
    app: Option<App>,
    rx: std::sync::mpsc::Receiver<Startup>,
    cmd_tx: std::sync::mpsc::Sender<StartupCmd>,
    status: String,
    login_url: Option<String>,
    need_login: bool,
    error: Option<String>,
}

impl Shell {
    fn command(&mut self, cmd: StartupCmd) {
        self.need_login = false;
        self.error = None;
        let _ = self.cmd_tx.send(cmd);
    }
}

impl eframe::App for Shell {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(app) = &mut self.app {
            app.save_settings();
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        debug_repaint(ctx);
        while self.app.is_none() {
            match self.rx.try_recv() {
                Ok(Startup::Ready(app)) => self.app = Some(*app),
                Ok(Startup::NeedLogin) => self.need_login = true,
                Ok(Startup::Status(s)) => {
                    self.status = s;
                    self.error = None;
                }
                Ok(Startup::LoginUrl(u)) => self.login_url = Some(u),
                Ok(Startup::Failed(e)) => self.error = Some(e),
                Err(_) => break,
            }
        }
        if let Some(app) = &mut self.app {
            let started = std::time::Instant::now();
            app.update(ctx, frame);
            debug_fps(started.elapsed());
            return;
        }

        let mut command = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() / 2.0 - 70.0).max(20.0));
                if let Some(err) = &self.error {
                    ui.label(egui::RichText::new(t!("login.connect_failed")).size(20.0));
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(err).weak());
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() / 2.0 - 130.0).max(0.0));
                        if ui.button(t!("common.retry")).clicked() {
                            command = Some(StartupCmd::Retry);
                        }
                        if ui.button(t!("login.login_again")).clicked() {
                            command = Some(StartupCmd::Relogin);
                        }
                    });
                } else if self.need_login {
                    ui.label(egui::RichText::new(t!("login.welcome")).size(22.0));
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(t!("login.prompt")).weak());
                    ui.add_space(12.0);
                    if ui.button(t!("login.sign_in")).clicked() {
                        command = Some(StartupCmd::Login);
                    }
                } else {
                    let msg = if self.status.is_empty() { t!("common.connecting") } else { self.status.as_str().into() };
                    ui.label(egui::RichText::new(msg).size(20.0).weak());
                    if let Some(url) = &self.login_url {
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new(t!("login.browser_fallback")).weak().small());
                        ui.add(egui::Label::new(egui::RichText::new(url).small().monospace()).truncate());
                        if ui.small_button(t!("login.copy_address")).clicked() {
                            ui.output_mut(|o| o.copied_text = url.clone());
                        }
                    }
                }
            });
        });
        if let Some(cmd) = command {
            self.command(cmd);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

fn main() -> eframe::Result<()> {
    // `_lock` y no `_`: con `_` el lock se soltaría al final de esta expresión.
    let Some(_instance_lock) = acquire_single_instance_lock() else {
        eprintln!("psst-egui is already running; not starting a second instance.");
        std::process::exit(0);
    };

    let console = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("error,psst_backend=info,psst_egui=info"),
    )
    .build();
    let level = console.filter();
    psst_backend::logfile::init(Box::new(console), level, env!("CARGO_PKG_VERSION"));

    // antes de `Playback::connect` y de crear otros hilos: mutar el entorno es `unsafe`.
    unsafe {
        std::env::set_var("PULSE_PROP_application.name", "Psst");
    }

    psst_backend::housekeeping::spawn_cache_cleanup(2 << 30, 30);
    lyrics::set_app_version(env!("CARGO_PKG_VERSION"));

    let saved = settings::load();
    settings::apply_ui_language(&saved.ui_language);
    let theme_source = theme::ThemeSource::from_setting(&saved.theme_source);
    let min_size = MIN_LAYOUT * settings::clamp_ui_scale(saved.ui_scale);
    let mut viewport = egui::ViewportBuilder::default()
        // app_id/WM_CLASS igual que `StartupWMClass` del .desktop: sin esto no hay reglas de ventana.
        .with_app_id("psst-egui")
        .with_transparent(true)
        .with_min_inner_size(min_size)
        .with_maximized(saved.window_maximized);
    if let Some(size) = saved.window_size {
        viewport = viewport.with_inner_size(egui::Vec2::from(size).max(min_size));
    }
    if let Some(pos) = saved.window_pos {
        viewport = viewport.with_position(pos);
    }
    let native_options = eframe::NativeOptions {
        viewport,
        // sin vsync: tapada por otra ventana, eglSwapBuffers espera un frame callback que no llega y Hyprland marca la app como "no responde".
        vsync: false,
        ..Default::default()
    };

    eframe::run_native(
        "psst-egui",
        native_options,
        Box::new(|cc| {
            theme::init(&cc.egui_ctx, theme_source);
            fonts::install_cjk_font(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            // el zoom por teclado propio de egui se apaga: Ctrl +/-/0 los maneja `handle_shortcuts`.
            cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
            cc.egui_ctx.set_zoom_factor(settings::clamp_ui_scale(settings::load().ui_scale));
            let (tx, rx) = std::sync::mpsc::channel();
            let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
            let ctx = cc.egui_ctx.clone();
            let _ = std::thread::Builder::new().name("startup".into()).spawn(move || startup_thread(ctx, tx, cmd_rx));
            Ok(Box::new(Shell {
                app: None,
                rx,
                cmd_tx,
                status: String::new(),
                login_url: None,
                need_login: false,
                error: None,
            }))
        }),
    )
}
