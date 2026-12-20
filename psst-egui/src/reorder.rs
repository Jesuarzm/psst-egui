//! Reordering the rows of a list by press and hold: the row lifts, follows the pointer, and
//! goes where it is dropped. Used by the playlist sidebar and the lyrics sources.

use eframe::egui::{self, Rect};

use crate::theme;

/// How long the left button must be held on a row, without moving, before it lifts and can
/// be dragged. Anything shorter, or a press that moves first, stays a normal click.
const LIFT_DELAY: f64 = 0.35;
/// Pointer movement, in points, that turns a held press back into a plain click.
const LIFT_TOLERANCE: f32 = 6.0;
/// Distance from the list edge at which a drag scrolls the list, in points.
const AUTOSCROLL_EDGE: f32 = 28.0;

/// Press-and-hold state of the rows of one list, each identified by a `K`.
pub struct Reorder<K> {
    press: Press<K>,
    /// the release that ends a lift must not also count as a click on the row
    swallow_click: bool,
}

#[derive(Clone)]
enum Press<K> {
    Idle,
    /// left button down on a row since `since`, not moved from `origin` yet
    Holding { row: K, since: f64, origin: egui::Pos2 },
    /// lifted: follows the pointer, held at `grab` from the row's top-left corner
    Lifted { row: K, grab: egui::Vec2 },
}

/// What [`Reorder::update`] found in this frame.
pub struct Moved<K> {
    /// the lifted row, the place of its top-left corner and its width, to draw it with [`floating`]
    pub lifted: Option<(K, egui::Pos2, f32)>,
    /// dropped in front of what was the row number `slot` (the number of rows = at the end)
    pub dropped: Option<(K, usize)>,
}

impl<K> Default for Reorder<K> {
    fn default() -> Self {
        Self { press: Press::Idle, swallow_click: false }
    }
}

impl<K: Clone + PartialEq> Reorder<K> {
    /// Before drawing the rows. Esc puts a lifted row back.
    pub fn begin(&mut self, ctx: &egui::Context) {
        if self.lifted().is_some() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.press = Press::Idle;
        }
        if ctx.input(|i| !i.pointer.primary_down() && !i.pointer.any_released()) {
            self.swallow_click = false;
        }
    }

    /// The row being dragged: draw it faded in its place.
    pub fn lifted(&self) -> Option<&K> {
        match &self.press {
            Press::Lifted { row, .. } => Some(row),
            _ => None,
        }
    }

    /// Whether a click on a row is a real one, not part of a drag.
    pub fn clickable(&self) -> bool {
        !self.swallow_click && self.lifted().is_none()
    }

    /// The left button just went down on the row of `response`. The right one never lifts it.
    pub fn pressed(ui: &egui::Ui, response: &egui::Response) -> bool {
        ui.input(|i| i.pointer.primary_pressed()) && response.is_pointer_button_down_on()
    }

    /// After drawing the movable `rows`, in display order and inside their scroll area;
    /// `pressed`: the one for which [`Self::pressed`] was true.
    pub fn update(&mut self, ui: &egui::Ui, rows: &[(K, Rect)], pressed: Option<K>) -> Moved<K> {
        let ctx = ui.ctx();
        let (time, pointer, primary_down, press_origin) =
            ctx.input(|i| (i.time, i.pointer.interact_pos(), i.pointer.primary_down(), i.pointer.press_origin()));
        let mut moved = Moved { lifted: None, dropped: None };
        if let (Some(row), Some(origin)) = (pressed, press_origin) {
            self.press = Press::Holding { row, since: time, origin };
        }

        match self.press.clone() {
            Press::Idle => {}
            Press::Holding { row, since, origin } => {
                let strayed = pointer.map_or(true, |pos| pos.distance(origin) > LIFT_TOLERANCE);
                if !primary_down || strayed {
                    self.press = Press::Idle;
                } else if time - since >= LIFT_DELAY {
                    if let Some((_, rect)) = rows.iter().find(|(r, _)| *r == row) {
                        self.press = Press::Lifted { row, grab: origin - rect.min };
                        self.swallow_click = true;
                    } else {
                        self.press = Press::Idle;
                    }
                    ctx.request_repaint();
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(LIFT_DELAY - (time - since)));
                }
            }
            Press::Lifted { row, grab } => {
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
                        moved.dropped = Some((row.clone(), slot));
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
                    moved.lifted = Some((row, pos - grab, first.width()));
                }
                if !primary_down {
                    self.press = Press::Idle;
                }
            }
        }
        moved
    }
}

/// The lifted row, drawn above everything at `top_left`: raised with a shadow and an accent edge.
pub fn floating(ctx: &egui::Context, id: &str, top_left: egui::Pos2, width: f32, row: impl FnOnce(&mut egui::Ui)) {
    egui::Area::new(egui::Id::new(id))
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
                    row(ui);
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, Event, Modifiers, PointerButton, Pos2};

    struct List {
        ctx: egui::Context,
        reorder: Reorder<u8>,
        time: f64,
        clicks: u32,
    }

    impl List {
        fn new() -> Self {
            Self { ctx: egui::Context::default(), reorder: Reorder::default(), time: 0.0, clicks: 0 }
        }

        /// One frame `wait` seconds later, with three rows of 20 pt; returns the drop.
        fn frame(&mut self, wait: f64, events: Vec<Event>) -> Option<(u8, usize)> {
            self.time += wait;
            let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 400.0));
            let input = egui::RawInput { time: Some(self.time), events, screen_rect: Some(screen), ..Default::default() };
            let mut dropped = None;
            let (reorder, clicks) = (&mut self.reorder, &mut self.clicks);
            let _ = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    reorder.begin(ctx);
                    let (mut rows, mut pressed) = (Vec::new(), None);
                    for row in 0..3u8 {
                        let rect = Rect::from_min_size(pos2(20.0, 100.0 + 20.0 * row as f32), egui::vec2(100.0, 20.0));
                        let response = ui.interact(rect, egui::Id::new(row), egui::Sense::click());
                        if Reorder::<u8>::pressed(ui, &response) {
                            pressed = Some(row);
                        }
                        *clicks += (response.clicked() && reorder.clickable()) as u32;
                        rows.push((row, rect));
                    }
                    dropped = reorder.update(ui, &rows, pressed).dropped;
                });
            });
            dropped
        }
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
    }

    fn escape() -> Event {
        Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    const FIRST: Pos2 = pos2(50.0, 110.0);
    const LAST: Pos2 = pos2(50.0, 155.0);

    #[test]
    fn hold_and_drop() {
        let mut l = List::new();
        l.frame(0.0, vec![Event::PointerMoved(FIRST)]);
        l.frame(0.1, vec![button(FIRST, true)]);
        assert!(l.reorder.lifted().is_none());
        l.frame(0.4, vec![]);
        assert_eq!(l.reorder.lifted(), Some(&0));
        assert_eq!(l.frame(0.1, vec![Event::PointerMoved(LAST)]), None);
        assert_eq!(l.frame(0.1, vec![button(LAST, false)]), Some((0, 3)));
        assert!(l.reorder.lifted().is_none());
        assert_eq!(l.clicks, 0);
    }

    #[test]
    fn a_short_press_is_a_click_and_moving_first_lifts_nothing() {
        let mut l = List::new();
        l.frame(0.0, vec![Event::PointerMoved(FIRST)]);
        l.frame(0.1, vec![button(FIRST, true)]);
        l.frame(0.1, vec![button(FIRST, false)]);
        assert_eq!(l.clicks, 1);
        l.frame(1.0, vec![button(FIRST, true)]);
        l.frame(0.1, vec![Event::PointerMoved(LAST)]);
        l.frame(1.0, vec![]);
        assert!(l.reorder.lifted().is_none());
    }

    #[test]
    fn escape_cancels() {
        let mut l = List::new();
        l.frame(0.0, vec![Event::PointerMoved(FIRST)]);
        l.frame(0.1, vec![button(FIRST, true)]);
        l.frame(0.4, vec![]);
        l.frame(0.1, vec![Event::PointerMoved(LAST), escape()]);
        assert!(l.reorder.lifted().is_none());
        assert_eq!(l.frame(0.1, vec![button(LAST, false)]), None);
    }
}
