//! Creating, editing and deleting playlists through the Web API: the dialogs, the playlist
//! context menu and applying the results to the sidebar and the on-disk cache.

use eframe::egui;
use psst_backend::actions::{self, PlaylistDetails};
use psst_backend::library::{self, PlaylistRef};
use psst_backend::{playlist_order, search};

use crate::{playlist_display_name, App};

/// Results of the Web API threads.
pub(crate) enum EditMsg {
    Details { uri: String, result: Result<PlaylistDetails, String> },
    Created { result: Result<String, String>, form: Form },
    Saved { uri: String, details: PlaylistDetails, cover: Option<Vec<u8>>, result: Result<(), String> },
    Removed { uri: String, name: String, own: bool, result: Result<(), String> },
    /// a local image made ready to upload
    Cover { result: Result<Vec<u8>, String> },
}

#[derive(Clone, Default)]
pub(crate) struct Form {
    name: String,
    description: String,
}

pub(crate) enum Dialog {
    Create { form: Form, busy: bool, error: Option<String> },
    Edit {
        uri: String,
        /// `None` while the current details load
        original: Option<PlaylistDetails>,
        form: Form,
        cover: Option<(Vec<u8>, egui::TextureHandle)>,
        cover_busy: bool,
        busy: bool,
        error: Option<String>,
    },
    Remove { uri: String, name: String, own: bool, busy: bool, error: Option<String> },
}

/// Chosen from a playlist's context menu; applied after drawing.
pub(crate) enum PlaylistMenu {
    Edit(String),
    Remove(String),
}

fn spawn(name: &str, job: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(job);
}

fn token() -> Result<String, String> {
    search::webapi_token_if_available().ok_or_else(|| t!("toast.no_webapi_token").to_string())
}

/// Connection notice for a dialog that uses `scopes`: not connected, or a token without them.
fn connection_notice(scopes: &[&str]) -> Option<String> {
    if !search::webapi_configured() {
        Some(t!("playlist_edit.not_connected").to_string())
    } else if search::webapi_missing_edit_scopes().iter().any(|s| scopes.contains(s)) {
        Some(t!("playlist_edit.reconnect").to_string())
    } else {
        None
    }
}

const PLAYLIST_SCOPES: [&str; 2] = ["playlist-modify-public", "playlist-modify-private"];

impl App {
    pub(crate) fn is_own_playlist(&self, p: &PlaylistRef) -> bool {
        p.uri.starts_with("spotify:playlist:") && p.owner == self.session.username()
    }

    /// Right-click menu of a sidebar row. Liked Songs has none.
    pub(crate) fn playlist_context_menu(&self, ui: &mut egui::Ui, p: &PlaylistRef, out: &mut Option<PlaylistMenu>) {
        if !p.uri.starts_with("spotify:playlist:") {
            ui.close_menu();
            return;
        }
        if self.is_own_playlist(p) {
            if ui.button(t!("playlist_edit.menu_edit")).clicked() {
                *out = Some(PlaylistMenu::Edit(p.uri.clone()));
                ui.close_menu();
            }
            if ui.button(t!("playlist_edit.menu_delete")).clicked() {
                *out = Some(PlaylistMenu::Remove(p.uri.clone()));
                ui.close_menu();
            }
        } else if ui.button(t!("playlist_edit.menu_remove")).clicked() {
            *out = Some(PlaylistMenu::Remove(p.uri.clone()));
            ui.close_menu();
        }
    }

    pub(crate) fn apply_playlist_menu(&mut self, choice: PlaylistMenu) {
        match choice {
            PlaylistMenu::Edit(uri) => self.open_edit_dialog(uri),
            PlaylistMenu::Remove(uri) => {
                let Some(p) = self.playlists.iter().find(|p| p.uri == uri) else { return };
                let (name, own) = (playlist_display_name(p).into_owned(), self.is_own_playlist(p));
                self.playlist_dialog = Some(Dialog::Remove { uri, name, own, busy: false, error: None });
            }
        }
    }

    pub(crate) fn open_create_dialog(&mut self) {
        self.playlist_dialog = Some(Dialog::Create { form: Form::default(), busy: false, error: None });
    }

    fn open_edit_dialog(&mut self, uri: String) {
        let Some(p) = self.playlists.iter().find(|p| p.uri == uri) else { return };
        let form = Form { name: p.name.clone(), description: p.description.clone() };
        let tx = self.edit_tx.clone();
        let fetch_uri = uri.clone();
        spawn("playlist-details", move || {
            let result = token().and_then(|t| actions::playlist_details(&t, &fetch_uri));
            tx.send(EditMsg::Details { uri: fetch_uri, result });
        });
        self.playlist_dialog =
            Some(Dialog::Edit { uri, original: None, form, cover: None, cover_busy: false, busy: false, error: None });
    }

    /// Reads, crops and re-encodes a local image off the UI thread.
    fn prepare_cover_from(&self, path: std::path::PathBuf) {
        let tx = self.edit_tx.clone();
        spawn("playlist-cover", move || {
            let result = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| actions::prepare_cover(&bytes));
            tx.send(EditMsg::Cover { result });
        });
    }

    fn pick_cover_file(&self) {
        let tx = self.edit_tx.clone();
        spawn("playlist-cover-pick", move || {
            let picked = rfd::FileDialog::new()
                .set_title(t!("playlist_edit.choose_image").to_string())
                .add_filter(t!("playlist_edit.images").to_string(), &["jpg", "jpeg", "png"])
                .pick_file();
            let Some(path) = picked else { return };
            let result = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| actions::prepare_cover(&bytes));
            tx.send(EditMsg::Cover { result });
        });
    }

    pub(crate) fn drain_edits(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.edit_rx.try_recv() {
            match msg {
                EditMsg::Details { uri, result } => {
                    if let Some(Dialog::Edit { uri: open, original, form, error, .. }) = &mut self.playlist_dialog {
                        if *open == uri {
                            match result {
                                Ok(details) => {
                                    *form = Form {
                                        name: details.name.clone(),
                                        description: details.description.clone().unwrap_or_default(),
                                    };
                                    *original = Some(details);
                                }
                                Err(e) => *error = Some(e),
                            }
                        }
                    }
                }
                EditMsg::Cover { result } => {
                    if let Some(Dialog::Edit { cover, cover_busy, error, .. }) = &mut self.playlist_dialog {
                        *cover_busy = false;
                        match result.and_then(|jpeg| {
                            let image = image::load_from_memory(&jpeg).map_err(|e| e.to_string())?.to_rgba8();
                            let size = [image.width() as usize, image.height() as usize];
                            let preview = egui::ColorImage::from_rgba_unmultiplied(size, &image);
                            Ok((jpeg, ctx.load_texture("playlist-cover-preview", preview, egui::TextureOptions::LINEAR)))
                        }) {
                            Ok(picked) => *cover = Some(picked),
                            Err(e) => *error = Some(e),
                        }
                    }
                }
                EditMsg::Created { result, form } => match result {
                    Ok(uri) => {
                        self.playlist_dialog = None;
                        let p = PlaylistRef {
                            name: form.name.clone(),
                            uri: uri.clone(),
                            track_count: 0,
                            cover_url: None,
                            fallback_cover: None,
                            description: form.description,
                            owner: self.session.username(),
                            revision: String::new(),
                        };
                        library::cache_upsert(&self.session.username(), &p);
                        self.local_changes.push((uri.clone(), Some(p.clone())));
                        self.playlists.push(p);
                        // a new playlist starts at the top of the Recent order
                        self.note_playlist_played(&uri);
                        let idx = self.playlists.len() - 1;
                        self.selected_playlist = Some(idx);
                        self.load_tracks(idx);
                        self.refresh_playlists_soon();
                        self.toast = Some((t!("playlist_edit.created", name = form.name).to_string(), std::time::Instant::now()));
                    }
                    Err(e) => {
                        if let Some(Dialog::Create { busy, error, .. }) = &mut self.playlist_dialog {
                            *busy = false;
                            *error = Some(e);
                        }
                    }
                },
                EditMsg::Saved { uri, details, cover, result } => {
                    if let Err(e) = result {
                        if let Some(Dialog::Edit { busy, error, .. }) = &mut self.playlist_dialog {
                            *busy = false;
                            *error = Some(e);
                        }
                        continue;
                    }
                    self.playlist_dialog = None;
                    if let Some(p) = self.playlists.iter_mut().find(|p| p.uri == uri) {
                        p.name = details.name.clone();
                        p.description = details.description.clone().unwrap_or_default();
                        let p = p.clone();
                        library::cache_upsert(&self.session.username(), &p);
                    }
                    if let Some(jpeg) = cover {
                        // shown right away; the refresh brings Spotify's copy once it is processed
                        if let Ok(image) = image::load_from_memory(&jpeg) {
                            let image = image.to_rgba8();
                            let size = [image.width() as usize, image.height() as usize];
                            let color = egui::ColorImage::from_rgba_unmultiplied(size, &image);
                            let texture = ctx.load_texture(format!("playlist-local-{uri}"), color, egui::TextureOptions::default());
                            self.playlist_textures.insert(uri.clone(), texture);
                        }
                    }
                    if self.loaded_playlist_uri.as_deref() == Some(uri.as_str()) {
                        self.tracks_label = details.name.clone();
                    }
                    self.refresh_playlists_soon();
                    self.toast = Some((t!("playlist_edit.saved").to_string(), std::time::Instant::now()));
                }
                EditMsg::Removed { uri, name, own, result } => {
                    if let Err(e) = result {
                        if let Some(Dialog::Remove { busy, error, .. }) = &mut self.playlist_dialog {
                            *busy = false;
                            *error = Some(e);
                        }
                        continue;
                    }
                    self.playlist_dialog = None;
                    self.forget_playlist(&uri);
                    let msg = if own { t!("playlist_edit.deleted", name = name) } else { t!("playlist_edit.removed", name = name) };
                    self.toast = Some((msg.to_string(), std::time::Instant::now()));
                }
            }
        }
    }

    /// Drops `uri` from the sidebar, the cache and the local orders; selection stays by URI.
    fn forget_playlist(&mut self, uri: &str) {
        let selected = self.selected_playlist.and_then(|i| self.playlists.get(i)).map(|p| p.uri.clone());
        self.playlists.retain(|p| p.uri != uri);
        self.local_changes.retain(|(u, _)| u != uri);
        self.local_changes.push((uri.to_string(), None));
        self.playlist_textures.remove(uri);
        library::cache_remove(&self.session.username(), uri);
        self.sidebar.custom.retain(|u| u != uri);
        playlist_order::save_custom(&self.sidebar.custom);
        if self.sidebar.recents.remove(uri).is_some() {
            playlist_order::save_recents(&self.sidebar.recents);
        }
        let liked = self.playlists.iter().position(|p| p.uri == playlist_order::LIKED_URI);
        match selected.filter(|s| s != uri) {
            Some(s) => self.selected_playlist = self.playlists.iter().position(|p| p.uri == s),
            None => {
                self.selected_playlist = liked;
                if let Some(i) = liked {
                    self.load_tracks(i);
                }
            }
        }
        if self.loaded_playlist_uri.as_deref() == Some(uri) {
            if let Some(i) = liked {
                self.selected_playlist = Some(i);
                self.load_tracks(i);
            }
        }
        self.refresh_playlists_soon();
    }

    /// The open dialog, if any, centered over a dimmed window.
    pub(crate) fn playlist_dialog_window(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.playlist_dialog.take() else { return };
        let busy = matches!(dialog, Dialog::Create { busy: true, .. } | Dialog::Edit { busy: true, .. } | Dialog::Remove { busy: true, .. });

        // dim and block everything behind the dialog
        egui::Area::new(egui::Id::new("playlist_dialog_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(egui::Pos2::ZERO)
            .constrain(false)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter().rect_filled(screen, 0.0, egui::Color32::from_black_alpha(120));
            });

        let title = match &dialog {
            Dialog::Create { .. } => t!("playlist_edit.create_title"),
            Dialog::Edit { .. } => t!("playlist_edit.edit_title"),
            Dialog::Remove { own: true, .. } => t!("playlist_edit.delete_title"),
            Dialog::Remove { own: false, .. } => t!("playlist_edit.remove_title"),
        };
        let mut close = !busy && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let mut submit = false;
        let mut pick_cover = false;
        let notice = match &dialog {
            Dialog::Create { .. } => connection_notice(&PLAYLIST_SCOPES),
            Dialog::Edit { .. } => connection_notice(&[PLAYLIST_SCOPES[0], PLAYLIST_SCOPES[1], "ugc-image-upload"]),
            Dialog::Remove { .. } => connection_notice(&["user-library-modify"]),
        };
        let connected = search::webapi_configured();
        egui::Window::new(title.to_string())
            .id(egui::Id::new("playlist_dialog"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.set_width(360.0);
                if let Some(notice) = &notice {
                    ui.label(egui::RichText::new(notice).color(ui.visuals().warn_fg_color));
                    ui.add_space(6.0);
                }
                let mut can_submit = connected && !busy;
                match &mut dialog {
                    Dialog::Create { form, error, .. } => {
                        form_fields(ui, form, !busy);
                        can_submit &= !form.name.trim().is_empty();
                        show_error(ui, error);
                    }
                    Dialog::Edit { uri, original, form, cover, cover_busy, error, .. } => {
                        if original.is_none() && error.is_none() {
                            ui.label(egui::RichText::new(t!("playlist_edit.loading")).weak());
                        }
                        let ready = original.is_some();
                        form_fields(ui, form, ready && !busy);
                        ui.add_space(8.0);
                        ui.label(t!("playlist_edit.cover"));
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(96.0, 96.0), egui::Sense::hover());
                            match (cover.as_ref(), self.playlists.iter().find(|p| p.uri == *uri)) {
                                (Some((_, texture)), _) => {
                                    egui::Image::new(texture).rounding(6.0).paint_at(ui, rect);
                                }
                                (None, Some(p)) => self.paint_playlist_cover(ui, p, rect, 6.0),
                                (None, None) => {}
                            }
                            ui.vertical(|ui| {
                                if ui.add_enabled(ready && !busy && !*cover_busy, egui::Button::new(t!("playlist_edit.choose_image"))).clicked() {
                                    pick_cover = true;
                                }
                                let hint = if *cover_busy { t!("playlist_edit.preparing") } else { t!("playlist_edit.drop_hint") };
                                ui.label(egui::RichText::new(hint).weak().small());
                            });
                        });
                        // an image dropped on the window becomes the new cover
                        let dropped = ui.ctx().input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
                        if let (Some(path), true) = (dropped, ready && !busy) {
                            *cover_busy = true;
                            self.prepare_cover_from(path);
                        }
                        let changed = original.as_ref().is_some_and(|o| {
                            o.name != form.name
                                || o.description.clone().unwrap_or_default() != form.description
                        });
                        can_submit &= ready && !*cover_busy && !form.name.trim().is_empty() && (changed || cover.is_some());
                        show_error(ui, error);
                    }
                    Dialog::Remove { name, own, error, .. } => {
                        let text = if *own {
                            t!("playlist_edit.delete_confirm", name = name)
                        } else {
                            t!("playlist_edit.remove_confirm", name = name)
                        };
                        ui.label(text);
                        show_error(ui, error);
                    }
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let action = match &dialog {
                        Dialog::Create { .. } => t!("playlist_edit.create"),
                        Dialog::Edit { .. } => t!("playlist_edit.save"),
                        Dialog::Remove { own: true, .. } => t!("playlist_edit.delete"),
                        Dialog::Remove { own: false, .. } => t!("playlist_edit.remove"),
                    };
                    if ui.add_enabled(can_submit, egui::Button::new(action)).clicked() {
                        submit = true;
                    }
                    if ui.add_enabled(!busy, egui::Button::new(t!("playlist_edit.cancel"))).clicked() {
                        close = true;
                    }
                    if busy {
                        ui.spinner();
                    }
                });
            });

        if pick_cover {
            self.pick_cover_file();
        }
        if submit {
            self.submit_dialog(&mut dialog);
        }
        if !close {
            self.playlist_dialog = Some(dialog);
        }
    }

    fn submit_dialog(&self, dialog: &mut Dialog) {
        let tx = self.edit_tx.clone();
        match dialog {
            Dialog::Create { form, busy, error } => {
                *busy = true;
                *error = None;
                let form = Form { name: form.name.trim().to_string(), ..form.clone() };
                spawn("playlist-create", move || {
                    let result = token().and_then(|t| actions::create_playlist(&t, &form.name, &form.description));
                    tx.send(EditMsg::Created { result, form });
                });
            }
            Dialog::Edit { uri, original, form, cover, busy, error, .. } => {
                *busy = true;
                *error = None;
                let details = PlaylistDetails {
                    name: form.name.trim().to_string(),
                    description: Some(form.description.clone()),
                };
                let details_changed = original.as_ref() != Some(&details);
                let (uri, cover) = (uri.clone(), cover.as_ref().map(|(jpeg, _)| jpeg.clone()));
                spawn("playlist-save", move || {
                    let result = token().and_then(|t| {
                        if details_changed {
                            actions::update_playlist(&t, &uri, &details)?;
                        }
                        if let Some(jpeg) = &cover {
                            actions::upload_cover(&t, &uri, jpeg)?;
                        }
                        Ok(())
                    });
                    tx.send(EditMsg::Saved { uri, details, cover, result });
                });
            }
            Dialog::Remove { uri, name, own, busy, error } => {
                *busy = true;
                *error = None;
                let (uri, name, own) = (uri.clone(), name.clone(), *own);
                spawn("playlist-remove", move || {
                    let result = token().and_then(|t| actions::remove_playlist_from_library(&t, &uri));
                    tx.send(EditMsg::Removed { uri, name, own, result });
                });
            }
        }
    }
}

fn form_fields(ui: &mut egui::Ui, form: &mut Form, enabled: bool) {
    ui.add_enabled_ui(enabled, |ui| {
        ui.label(t!("playlist_edit.name"));
        // with a translucent theme the fields' usual background is the window's: make them stand out
        ui.visuals_mut().extreme_bg_color = crate::theme::card_fill().to_opaque();
        ui.add(egui::TextEdit::singleline(&mut form.name).desired_width(f32::INFINITY).char_limit(100));
        ui.add_space(4.0);
        ui.label(t!("playlist_edit.description"));
        ui.add(
            egui::TextEdit::multiline(&mut form.description)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .char_limit(300),
        );
    });
}

fn show_error(ui: &mut egui::Ui, error: &Option<String>) {
    if let Some(e) = error {
        ui.add_space(6.0);
        ui.label(egui::RichText::new(e).color(ui.visuals().error_fg_color));
    }
}
