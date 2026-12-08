//! Playlist sidebar: sort modes (Spotify / Recent / Custom), drag-and-drop reordering,
//! compact mode (covers only) and the generated "Liked Songs" cover.
//!
//! `App::playlists` stays in Spotify order, so `selected_playlist` and every other index
//! into it keep pointing at the same playlist; only the display order changes here.

use eframe::egui;
use psst_backend::library::PlaylistRef;
use psst_backend::playlist_order::{self, Recents, SortMode, LIKED_URI};

use crate::{anim, overlay, playlist_display_name, theme, App};

/// How long the left button must be held on a row, without moving, before it lifts and can
/// be dragged. Anything shorter, or a press that moves first, stays a normal click.
pub const LIFT_DELAY: f64 = 0.35;
/// Pointer movement, in points, that turns a held press back into a plain click.
const LIFT_TOLERANCE: f32 = 6.0;

/// Panel width in compact mode: the cover plus row and panel margins.
pub(crate) const COMPACT_WIDTH: f32 = 64.0;
pub(crate) const MIN_WIDTH: f32 = 160.0;
/// largest share of the window the expanded sidebar may take
const MAX_SHARE: f32 = 0.3;
const THUMB: f32 = 32.0;
const COMPACT_THUMB: f32 = 36.0;
/// Distance from the list edge at which a drag scrolls the list, in points.
const AUTOSCROLL_EDGE: f32 = 28.0;

pub(crate) struct Sidebar {
    pub sort: SortMode,
    pub custom: Vec<String>,
    pub recents: Recents,
    pub compact: bool,
    /// width before going compact, to animate back to it
    expanded_width: f32,
    press: Press,
    /// the release that ends a lift must not also count as a click on the row
    swallow_click: bool,
}

/// Press-and-hold state of the playlist rows.
#[derive(Clone)]
enum Press {
    Idle,
    /// left button down on a row since `since`, not moved from `origin` yet
    Holding { uri: String, since: f64, origin: egui::Pos2 },
    /// lifted: follows the pointer, held at `grab` from the row's top-left corner
    Lifted { uri: String, grab: egui::Vec2 },
}

impl Sidebar {
    pub fn load(sort: &str, compact: bool) -> Self {
        Sidebar {
            sort: SortMode::from_setting(sort),
            custom: playlist_order::load_custom(),
            recents: playlist_order::load_recents(),
            compact,
            expanded_width: 220.0,
            press: Press::Idle,
            swallow_click: false,
        }
    }
}

fn sort_label(mode: SortMode) -> std::borrow::Cow<'static, str> {
    match mode {
        SortMode::Spotify => t!("sidebar.sort_spotify"),
        SortMode::Recent => t!("sidebar.sort_recent"),
        SortMode::Custom => t!("sidebar.sort_custom"),
    }
}

enum RowClick {
    Select(usize),
    Play(usize),
}

impl App {
    /// Indices into `self.playlists` in display order; Liked Songs first.
    pub(crate) fn sidebar_order(&self) -> Vec<usize> {
        let uris: Vec<&str> = self.playlists.iter().map(|p| p.uri.as_str()).collect();
        playlist_order::arrange(&uris, self.sidebar.sort, &self.sidebar.recents, &self.sidebar.custom)
    }

    /// Width the expanded sidebar takes in a window `screen` points wide.
    pub(crate) fn sidebar_expanded_width(&self, screen: f32) -> f32 {
        self.sidebar.expanded_width.min(screen * MAX_SHARE).max(MIN_WIDTH)
    }

    /// A queue was loaded from (or resumed in) `uri`: it moves to the top of the Recent order.
    pub(crate) fn note_playlist_played(&mut self, uri: &str) {
        if uri == LIKED_URI || !self.playlists.iter().any(|p| p.uri == uri) {
            return;
        }
        playlist_order::touch(&mut self.sidebar.recents, uri);
        playlist_order::save_recents(&self.sidebar.recents);
    }

    pub(crate) fn toggle_playlists_compact(&mut self) {
        self.sidebar.compact = !self.sidebar.compact;
        self.save_settings();
    }

    fn set_playlist_sort(&mut self, mode: SortMode) {
        if self.sidebar.sort != mode {
            self.sidebar.sort = mode;
            self.save_settings();
        }
    }

    fn reset_playlist_order(&mut self) {
        self.sidebar.custom.clear();
        playlist_order::save_custom(&[]);
    }

    /// Drops `uri` in front of the row now at `slot` (counted without Liked Songs). From
    /// another mode the current order becomes the starting point of the custom one.
    fn drop_playlist(&mut self, uri: &str, slot: usize) {
        let mut order: Vec<String> = self
            .sidebar_order()
            .into_iter()
            .map(|i| self.playlists[i].uri.clone())
            .filter(|u| u != LIKED_URI)
            .collect();
        playlist_order::move_to(&mut order, uri, slot);
        playlist_order::save_custom(&order);
        self.sidebar.custom = order;
        if self.sidebar.sort != SortMode::Custom {
            self.set_playlist_sort(SortMode::Custom);
            self.toast = Some((t!("sidebar.switched_to_custom").to_string(), std::time::Instant::now()));
        }
    }

    pub(crate) fn playlists_sidebar(&mut self, ctx: &egui::Context) {
        // a narrow window compacts the sidebar without touching the setting
        let compact = self.sidebar.compact || self.narrow.compact_sidebar;
        let t = if self.animations {
            anim::toggle(ctx, egui::Id::new("playlists_compact"), compact, anim::PANEL)
        } else if compact {
            1.0
        } else {
            0.0
        };
        // ancho acotado: sin tope este panel no cede al angostar la ventana.
        let max = (ctx.screen_rect().width() * MAX_SHARE).max(MIN_WIDTH);
        let mut panel = egui::SidePanel::left("playlists");
        panel = if t <= 0.0 {
            panel.width_range(MIN_WIDTH..=max)
        } else {
            let expanded = self.sidebar.expanded_width.clamp(MIN_WIDTH, max);
            panel.resizable(false).exact_width(egui::lerp(expanded..=COMPACT_WIDTH, t))
        };
        if compact {
            panel = panel.frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(4.0, 2.0)));
        }
        let response = panel.show(ctx, |ui| self.sidebar_contents(ui, compact, false)).response;
        if t <= 0.0 {
            self.sidebar.expanded_width = response.rect.width();
        }
    }

    /// The playlist sidebar shown over the lyrics view, from its "Playlists" button. Closes
    /// after a double click starts a playlist.
    pub(crate) fn playlists_overlay(&mut self, ctx: &egui::Context, region: egui::Rect) {
        if !self.lyrics_visible || self.settings_ui.open {
            self.playlists_overlay = false;
        }
        let width = self.sidebar.expanded_width.clamp(240.0, 320.0);
        let mut played = false;
        let close = overlay::show(
            ctx,
            egui::Id::new("playlists_overlay"),
            self.playlists_overlay,
            self.animations,
            region,
            overlay::Side::Left,
            width,
            |ui| played = self.sidebar_contents(ui, false, true),
        );
        if close || played {
            self.playlists_overlay = false;
        }
    }

    /// Returns true when a double click started a playlist.
    fn sidebar_contents(&mut self, ui: &mut egui::Ui, compact: bool, in_overlay: bool) -> bool {
        self.sidebar_header(ui, compact, in_overlay);
        ui.add_space(4.0);

        let order = self.sidebar_order();
        let ctx = ui.ctx().clone();
        let (time, pointer, primary_down, primary_pressed, any_released, press_origin) = ctx.input(|i| {
            let p = &i.pointer;
            (i.time, p.interact_pos(), p.primary_down(), p.primary_pressed(), p.any_released(), p.press_origin())
        });
        if let Press::Lifted { .. } = self.sidebar.press {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                self.sidebar.press = Press::Idle;
            }
        }
        if !primary_down && !any_released {
            self.sidebar.swallow_click = false;
        }
        let lifted = match &self.sidebar.press {
            Press::Lifted { uri, grab } => Some((uri.clone(), *grab)),
            _ => None,
        };

        let mut click = None;
        let mut menu = None;
        let mut dropped: Option<(String, usize)> = None;
        // drag-to-scroll off: moving a lifted row must not drag the list along
        egui::ScrollArea::vertical().auto_shrink([false, true]).drag_to_scroll(false).show(ui, |ui| {
            // movable rows (all but Liked Songs), in display order, for the drop slot
            let mut rows: Vec<(String, egui::Rect)> = Vec::new();
            let mut pressed = None;
            for &i in &order {
                let p = &self.playlists[i];
                let selected = self.selected_playlist == Some(i);
                let is_lifted = lifted.as_ref().is_some_and(|(uri, _)| *uri == p.uri);
                let rect = ui
                    .scope(|ui| {
                        if is_lifted {
                            // its place stays, faded, while the row itself follows the pointer
                            ui.set_opacity(0.35);
                        }
                        self.playlist_row(ui, p, selected, compact)
                    })
                    .inner
                    .rect;
                let mut response = ui.interact(rect, egui::Id::new(("playlist_row", &p.uri)), egui::Sense::click());
                if compact && lifted.is_none() {
                    response = response.on_hover_text(playlist_display_name(p));
                }
                if p.uri != LIKED_URI && lifted.is_none() {
                    response.context_menu(|ui| self.playlist_context_menu(ui, p, &mut menu));
                }
                if p.uri != LIKED_URI {
                    rows.push((p.uri.clone(), rect));
                    // left button only: the right one never lifts a row
                    if primary_pressed && response.is_pointer_button_down_on() {
                        pressed = Some(p.uri.clone());
                    }
                }
                if self.sidebar.swallow_click || lifted.is_some() {
                    continue;
                }
                if response.double_clicked() {
                    click = Some(RowClick::Play(i));
                } else if response.clicked() {
                    click = Some(RowClick::Select(i));
                }
            }
            if let (Some(uri), Some(origin)) = (pressed, press_origin) {
                self.sidebar.press = Press::Holding { uri, since: time, origin };
            }

            match self.sidebar.press.clone() {
                Press::Idle => {}
                Press::Holding { uri, since, origin } => {
                    let moved = pointer.map_or(true, |pos| pos.distance(origin) > LIFT_TOLERANCE);
                    if !primary_down || moved {
                        self.sidebar.press = Press::Idle;
                    } else if time - since >= LIFT_DELAY {
                        if let Some((_, rect)) = rows.iter().find(|(u, _)| *u == uri) {
                            self.sidebar.press = Press::Lifted { uri, grab: origin - rect.min };
                            self.sidebar.swallow_click = true;
                        } else {
                            self.sidebar.press = Press::Idle;
                        }
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(std::time::Duration::from_secs_f64(LIFT_DELAY - (time - since)));
                    }
                }
                Press::Lifted { uri, grab } => {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                    let clip = ui.clip_rect();
                    if let (Some(pos), Some((_, first))) = (pointer, rows.first()) {
                        let inside = clip.contains(pos);
                        let slot = rows.iter().position(|(_, r)| pos.y < r.center().y).unwrap_or(rows.len());
                        if inside {
                            let gap = ui.spacing().item_spacing.y / 2.0;
                            let y = rows.get(slot).map_or_else(|| rows[rows.len() - 1].1.bottom() + gap, |(_, r)| r.top() - gap);
                            ui.painter().hline(first.x_range(), y, egui::Stroke::new(2.0_f32, theme::accent_color()));
                        }
                        if !primary_down && inside {
                            dropped = Some((uri.clone(), slot));
                        }
                        // near the top or bottom edge the list scrolls under the lifted row
                        if clip.x_range().contains(pos.x) {
                            let delta = if pos.y < clip.top() + AUTOSCROLL_EDGE {
                                6.0
                            } else if pos.y > clip.bottom() - AUTOSCROLL_EDGE {
                                -6.0
                            } else {
                                0.0
                            };
                            if delta != 0.0 {
                                ui.scroll_with_delta(egui::vec2(0.0, delta));
                                ctx.request_repaint();
                            }
                        }
                        if let Some(p) = self.playlists.iter().find(|p| p.uri == uri) {
                            self.lifted_row(&ctx, p, pos - grab, first.width(), compact);
                        }
                    }
                    if !primary_down {
                        self.sidebar.press = Press::Idle;
                    }
                }
            }
        });

        if let Some((uri, slot)) = dropped {
            self.drop_playlist(&uri, slot);
        }
        if let Some(choice) = menu {
            self.apply_playlist_menu(choice);
        }
        match click {
            Some(RowClick::Play(i)) => {
                self.play_playlist_now(i);
                return true;
            }
            Some(RowClick::Select(i)) => {
                self.selected_playlist = Some(i);
                self.load_tracks(i);
            }
            None => {}
        }
        false
    }

    /// The lifted row, drawn above everything at `top_left`: raised with a shadow and an accent edge.
    fn lifted_row(&self, ctx: &egui::Context, p: &PlaylistRef, top_left: egui::Pos2, width: f32, compact: bool) {
        egui::Area::new(egui::Id::new("playlist_lifted"))
            .order(egui::Order::Tooltip)
            .fixed_pos(top_left)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::default()
                    .fill(ui.visuals().panel_fill)
                    .rounding(theme::rounding())
                    .stroke(egui::Stroke::new(1.5_f32, theme::accent_color()))
                    .shadow(egui::Shadow {
                        offset: egui::vec2(0.0, 6.0),
                        blur: 16.0,
                        spread: 0.0,
                        color: egui::Color32::from_black_alpha(110),
                    })
                    .show(ui, |ui| {
                        ui.set_width(width);
                        self.playlist_row(ui, p, true, compact);
                    });
            });
    }

    fn sidebar_header(&mut self, ui: &mut egui::Ui, compact: bool, in_overlay: bool) {
        if compact {
            // compacted by a narrow window: expanding would have no effect, say why
            let forced = self.narrow.compact_sidebar && !self.sidebar.compact;
            ui.vertical_centered(|ui| {
                if ui
                    .add_enabled(!forced, egui::Button::new("»"))
                    .on_hover_text(t!("sidebar.expand"))
                    .on_disabled_hover_text(t!("sidebar.auto_compact"))
                    .clicked()
                {
                    self.toggle_playlists_compact();
                }
            });
            return;
        }
        ui.horizontal(|ui| {
            ui.heading(t!("sidebar.playlists"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !in_overlay && ui.button("«").on_hover_text(t!("sidebar.compact")).clicked() {
                    self.toggle_playlists_compact();
                }
                if ui.button("+").on_hover_text(t!("playlist_edit.new_tooltip")).clicked() {
                    self.open_create_dialog();
                }
                let mut chosen = None;
                let mut reset = false;
                ui.menu_button("⇅", |ui| {
                    for mode in SortMode::ALL {
                        if ui.radio(self.sidebar.sort == mode, sort_label(mode)).clicked() {
                            chosen = Some(mode);
                            ui.close_menu();
                        }
                    }
                    ui.label(egui::RichText::new(t!("sidebar.custom_hint")).weak().small());
                    ui.separator();
                    let can_reset = !self.sidebar.custom.is_empty();
                    if ui.add_enabled(can_reset, egui::Button::new(t!("sidebar.reset_order"))).clicked() {
                        reset = true;
                        ui.close_menu();
                    }
                })
                .response
                .on_hover_text(t!("sidebar.sort_by", mode = sort_label(self.sidebar.sort)));
                if let Some(mode) = chosen {
                    self.set_playlist_sort(mode);
                }
                if reset {
                    self.reset_playlist_order();
                }
            });
        });
    }

    fn playlist_row(&self, ui: &mut egui::Ui, p: &PlaylistRef, selected: bool, compact: bool) -> egui::Response {
        let fill = if selected { theme::card_fill() } else { egui::Color32::TRANSPARENT };
        let margin = if compact { egui::Margin::same(6.0) } else { egui::Margin::symmetric(8.0, 6.0) };
        egui::Frame::default()
            .fill(fill)
            .rounding(theme::rounding())
            .inner_margin(margin)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if compact {
                    ui.vertical_centered(|ui| {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(COMPACT_THUMB, COMPACT_THUMB), egui::Sense::hover());
                        self.paint_playlist_cover(ui, p, rect, 5.0);
                    });
                    return;
                }
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(THUMB, THUMB), egui::Sense::hover());
                    self.paint_playlist_cover(ui, p, rect, 4.0);
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(playlist_display_name(p)).truncate());
                        if p.track_count > 0 {
                            ui.label(egui::RichText::new(t!("sidebar.song_count", count = p.track_count)).weak().small());
                        }
                    });
                });
            })
            .response
    }

    /// Cover of `p` in `rect`: the generated one for Liked Songs, the cached image, or a placeholder.
    pub(crate) fn paint_playlist_cover(&self, ui: &egui::Ui, p: &PlaylistRef, rect: egui::Rect, rounding: f32) {
        if p.uri == LIKED_URI {
            paint_liked_cover(ui, rect, rounding);
        } else if let Some(texture) = self.playlist_textures.get(&p.uri) {
            egui::Image::new(texture).rounding(rounding).paint_at(ui, rect);
        } else {
            ui.painter().rect_filled(rect, rounding, ui.visuals().faint_bg_color);
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "♪",
                egui::FontId::proportional(rect.height() * 0.45),
                ui.visuals().weak_text_color(),
            );
        }
    }
}

/// Liked Songs cover, made by the app: a diagonal gradient of the theme accent with a heart
/// drawn on top, so it follows the theme and stays sharp at any size.
pub(crate) fn paint_liked_cover(ui: &egui::Ui, rect: egui::Rect, rounding: f32) {
    let accent = theme::accent_color();
    let gradient = gradient_texture(ui.ctx(), accent);
    egui::Image::new((gradient.id(), rect.size())).rounding(rounding).paint_at(ui, rect);

    // light accents get a dark heart, so it never disappears into the gradient
    let [r, g, b, _] = accent.to_array();
    let luma = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0;
    let color = if luma > 0.6 { egui::Color32::from_gray(30) } else { egui::Color32::WHITE };
    let heart = Heart::new(rect.center(), rect.width().min(rect.height()) * 0.52);
    let painter = ui.painter();
    // all convex, so every piece gets egui's anti-aliasing
    painter.add(egui::Shape::convex_polygon(heart.square.to_vec(), color, egui::Stroke::NONE));
    for center in heart.lobes {
        painter.circle_filled(center, heart.radius, color);
    }
}

/// A heart as a square standing on one corner with a circle on each upper side.
struct Heart {
    square: [egui::Pos2; 4],
    lobes: [egui::Pos2; 2],
    radius: f32,
}

impl Heart {
    /// Heart `width` wide, its bounding box centered on `center`.
    fn new(center: egui::Pos2, width: f32) -> Self {
        // with diagonal `d`: width = d/2 + 2r = d (1/2 + 1/√2); top = -d/4 - r, bottom = d/2
        let d = width / (0.5 + std::f32::consts::FRAC_1_SQRT_2);
        let radius = d * std::f32::consts::FRAC_1_SQRT_2 / 2.0;
        let c = center + egui::vec2(0.0, ((d / 4.0 + radius) - d / 2.0) / 2.0);
        let h = d / 2.0;
        Heart {
            square: [c + egui::vec2(0.0, -h), c + egui::vec2(h, 0.0), c + egui::vec2(0.0, h), c + egui::vec2(-h, 0.0)],
            lobes: [c + egui::vec2(-d / 4.0, -d / 4.0), c + egui::vec2(d / 4.0, -d / 4.0)],
            radius,
        }
    }

    #[cfg(test)]
    fn bounds(&self) -> egui::Rect {
        let mut r = egui::Rect::from_points(&self.square);
        for c in self.lobes {
            r = r.union(egui::Rect::from_center_size(c, egui::Vec2::splat(2.0 * self.radius)));
        }
        r
    }
}

/// Gradient for [`paint_liked_cover`], cached per accent color.
fn gradient_texture(ctx: &egui::Context, accent: egui::Color32) -> egui::TextureHandle {
    let id = egui::Id::new("liked_cover_gradient");
    if let Some((color, texture)) = ctx.data(|d| d.get_temp::<(egui::Color32, egui::TextureHandle)>(id)) {
        if color == accent {
            return texture;
        }
    }
    let mix = |c: egui::Color32, to: u8, amount: f32| {
        let m = |v: u8| (v as f32 + (to as f32 - v as f32) * amount).round() as u8;
        [m(c.r()), m(c.g()), m(c.b())]
    };
    let (light, dark) = (mix(accent, 255, 0.18), mix(accent, 0, 0.5));
    const SIDE: usize = 64;
    let mut pixels = Vec::with_capacity(SIDE * SIDE);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let t = (x + y) as f32 / (2 * (SIDE - 1)) as f32;
            let c = |i: usize| (light[i] as f32 + (dark[i] as f32 - light[i] as f32) * t).round() as u8;
            pixels.push(egui::Color32::from_rgb(c(0), c(1), c(2)));
        }
    }
    let image = egui::ColorImage { size: [SIDE, SIDE], pixels };
    let texture = ctx.load_texture("liked_cover_gradient", image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, (accent, texture.clone())));
    texture
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heart_fits_its_box() {
        let heart = Heart::new(egui::pos2(10.0, 20.0), 32.0);
        let bounds = heart.bounds();
        assert!((bounds.width() - 32.0).abs() < 0.01, "{bounds:?}");
        assert!((bounds.center() - egui::pos2(10.0, 20.0)).length() < 0.01, "{bounds:?}");
    }
}
