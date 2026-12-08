//! Narrow windows: which side panels fit, and side panels shown as overlays over the main view.
//!
//! Tiling compositors (Hyprland) ignore the minimum window size, so the layout has to degrade
//! on its own: first the playlist sidebar goes compact, and only if Now Playing still doesn't
//! fit as a side panel it is shown on top of the main view instead.

use eframe::egui;

use crate::anim;

/// How the side panels fit a window `width` points wide.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub(crate) struct NarrowLayout {
    /// the playlist sidebar shows covers only, whatever the user setting says
    pub compact_sidebar: bool,
    /// Now Playing doesn't fit as a side panel: show it as an overlay
    pub now_playing_overlay: bool,
}

/// Minimum widths, in points, that decide [`NarrowLayout`].
pub(crate) struct Widths {
    pub central: f32,
    pub sidebar: f32,
    pub sidebar_compact: f32,
    pub now_playing: f32,
}

impl NarrowLayout {
    /// `sidebar_shown` is false in the lyrics view, which has no sidebar.
    pub fn for_width(width: f32, w: &Widths, now_playing_open: bool, sidebar_shown: bool) -> Self {
        let now_playing = if now_playing_open { w.now_playing } else { 0.0 };
        let sidebar = if sidebar_shown { w.sidebar } else { 0.0 };
        if width >= w.central + sidebar + now_playing {
            return NarrowLayout::default();
        }
        let sidebar = if sidebar_shown { w.sidebar_compact } else { 0.0 };
        NarrowLayout {
            compact_sidebar: sidebar_shown,
            now_playing_overlay: now_playing_open && width < w.central + sidebar + now_playing,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Side {
    Left,
    Right,
}

/// A side panel drawn over `region` (the area between the top and bottom bars), with a dimmed
/// backdrop. Slides in and out in Animated mode. Returns true when it asks to close: Esc, or a
/// click on the backdrop.
pub(crate) fn show(
    ctx: &egui::Context,
    id: egui::Id,
    open: bool,
    animations: bool,
    region: egui::Rect,
    side: Side,
    width: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> bool {
    let t = if animations {
        anim::toggle(ctx, id.with("shown"), open, anim::PANEL)
    } else if open {
        1.0
    } else {
        0.0
    };
    if t <= 0.0 {
        return false;
    }
    let width = width.min(region.width());

    // below the panel and any popup (Foreground), above the regular panels
    let backdrop_clicked = egui::Area::new(id.with("backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(region.min)
        .constrain(false)
        .interactable(open)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(region.size(), egui::Sense::click());
            ui.painter().rect_filled(rect, 0.0, egui::Color32::from_black_alpha((120.0 * t) as u8));
            response.clicked()
        })
        .inner;

    let x = match side {
        Side::Left => region.left() - (1.0 - t) * width,
        Side::Right => region.right() - t * width,
    };
    let style = ctx.style();
    // opaque even with a translucent theme: the main view is under it
    let frame = egui::Frame::side_top_panel(&style)
        .fill(style.visuals.panel_fill.to_opaque())
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .shadow(egui::Shadow { offset: egui::vec2(0.0, 0.0), blur: 24.0, spread: 0.0, color: egui::Color32::from_black_alpha(120) });
    let margin = frame.total_margin().sum();
    egui::Area::new(id.with("panel"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(x, region.top()))
        .constrain(false)
        .interactable(open)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width((width - margin.x).max(0.0));
                ui.set_height((region.height() - margin.y).max(0.0));
                add_contents(ui);
            });
        });

    let escape = open && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    open && (backdrop_clicked || escape)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: Widths = Widths { central: 400.0, sidebar: 160.0, sidebar_compact: 64.0, now_playing: 260.0 };

    fn layout(width: f32, open: bool, sidebar: bool) -> (bool, bool) {
        let l = NarrowLayout::for_width(width, &W, open, sidebar);
        (l.compact_sidebar, l.now_playing_overlay)
    }

    #[test]
    fn wide_window_keeps_everything() {
        assert_eq!(layout(820.0, true, true), (false, false));
        assert_eq!(layout(560.0, false, true), (false, false));
    }

    #[test]
    fn compact_sidebar_first_then_overlay() {
        // 724 = 400 + 64 + 260: Now Playing still fits next to the compact sidebar
        assert_eq!(layout(800.0, true, true), (true, false));
        assert_eq!(layout(724.0, true, true), (true, false));
        assert_eq!(layout(700.0, true, true), (true, true));
    }

    #[test]
    fn closed_panel_only_compacts_when_even_the_sidebar_doesnt_fit() {
        assert_eq!(layout(540.0, false, true), (true, false));
    }

    #[test]
    fn lyrics_view_has_no_sidebar_to_compact() {
        assert_eq!(layout(700.0, true, false), (false, false));
        assert_eq!(layout(600.0, true, false), (false, true));
    }
}
