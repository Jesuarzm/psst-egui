//! The "No connection" strip over the main view.

use std::time::{Duration, Instant};

use eframe::egui;

use crate::theme;

/// How long "Connected" stays after the connection is back.
const BACK_FOR: Duration = Duration::from_millis(2_500);
const INDICATOR: f32 = 12.0;

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum Banner {
    #[default]
    Hidden,
    Lost,
    Back(Instant),
}

impl Banner {
    fn next(self, lost: bool, now: Instant) -> Self {
        match self {
            _ if lost => Banner::Lost,
            Banner::Lost => Banner::Back(now),
            Banner::Back(since) if now.duration_since(since) >= BACK_FOR => Banner::Hidden,
            other => other,
        }
    }

    /// Once a frame, before drawing.
    pub fn update(&mut self, ctx: &egui::Context, lost: bool) {
        let now = Instant::now();
        *self = self.next(lost, now);
        if let Banner::Back(since) = self {
            ctx.request_repaint_after(BACK_FOR.saturating_sub(now.duration_since(*since)));
        }
    }

    /// Takes a strip at the top of what the side panels left free.
    pub fn show(self, ctx: &egui::Context, animations: bool) {
        let frame = egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(8.0, 4.0));
        let panel = egui::TopBottomPanel::top("connection_banner").show_separator_line(false).resizable(false).frame(frame);
        let open = self != Banner::Hidden;
        if animations {
            panel.show_animated(ctx, open, |ui| self.contents(ui, animations));
        } else if open {
            panel.show(ctx, |ui| self.contents(ui, animations));
        }
    }

    fn contents(self, ui: &mut egui::Ui, animations: bool) {
        let lost = self == Banner::Lost;
        let text = if lost { t!("net.lost") } else { t!("net.back") };
        let color = if lost { ui.visuals().warn_fg_color } else { theme::accent_color() };
        let font = egui::TextStyle::Body.resolve(ui.style());
        let width = ui.available_width();
        let galley = ui.painter().layout(text.into_owned(), font, color, (width - INDICATOR - 8.0).max(40.0));
        let total = INDICATOR + 8.0 + galley.size().x;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, galley.size().y.max(INDICATOR)), egui::Sense::hover());
        let left = rect.center().x - total / 2.0;
        let dot = egui::Rect::from_center_size(egui::pos2(left + INDICATOR / 2.0, rect.center().y), egui::Vec2::splat(INDICATOR));
        if lost && animations {
            egui::Spinner::new().color(color).paint_at(ui, dot);
        } else if lost {
            // Fast mode: nothing that needs repainting
            ui.painter().circle_stroke(dot.center(), INDICATOR / 2.0 - 2.0, egui::Stroke::new(1.5_f32, color));
        } else {
            ui.painter().circle_filled(dot.center(), INDICATOR / 2.0 - 2.0, color);
        }
        ui.painter().galley(egui::pos2(left + INDICATOR + 8.0, rect.center().y - galley.size().y / 2.0), galley, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_connected_for_a_moment() {
        let start = Instant::now();
        let b = Banner::Hidden;
        assert_eq!(b.next(false, start), Banner::Hidden);
        let b = b.next(true, start);
        assert_eq!(b, Banner::Lost);
        let b = b.next(false, start + Duration::from_secs(60));
        assert!(matches!(b, Banner::Back(_)));
        let later = start + Duration::from_secs(61);
        assert_eq!(b.next(false, later), b);
        // lost again meanwhile
        assert_eq!(b.next(true, later), Banner::Lost);
        assert_eq!(b.next(false, later + BACK_FOR), Banner::Hidden);
    }
}
