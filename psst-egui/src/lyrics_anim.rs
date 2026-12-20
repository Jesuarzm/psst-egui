//! Synced lyrics in Animated mode: the position, size and opacity of the lines ease
//! towards the current one, with more lines of context than the Fast view.

use std::{sync::Arc, time::Duration};

use eframe::egui::{self, Color32, FontId, Galley};
use psst_backend::lyrics::{self, LyricLine};

use crate::{anim, karaoke};

/// shown for a break without vocals
const PAUSE: &str = "♪";

/// lines shown above and below the current one, unless the settings say otherwise
pub const DEFAULT_CONTEXT: usize = 4;
/// vertical space between lines, in points
const GAP: f32 = 14.0;
/// lay out the next line ahead of its turn (see [`View::prewarm`])
const PREWARM: bool = true;

pub struct View<'a> {
    pub lines: &'a [LyricLine],
    /// shown under each line when present (empty strings are skipped)
    pub pronunciation: Option<&'a [String]>,
    pub translation: Option<&'a [String]>,
    pub karaoke: bool,
    /// a separate animation per track: a new song starts on its line instead of scrolling
    pub track: (Option<&'a str>, Option<lyrics::LyricsSource>),
    pub accent: Color32,
    /// lines shown above and below the current one
    pub context: usize,
}

/// [`anim::LYRICS_LEAD`], to the millisecond
fn lead() -> Duration {
    Duration::from_millis((anim::LYRICS_LEAD * 1000.0).round().max(0.0) as u64)
}

/// Line the layout moves to at `position`: the one starting within [`anim::LYRICS_LEAD`].
pub fn layout_line(lines: &[LyricLine], position: Duration) -> Option<usize> {
    let ahead = position + lead();
    lines.iter().rposition(|l| l.start <= ahead)
}

/// When the layout next has to change: [`anim::LYRICS_LEAD`] before the next line starts.
pub fn next_change(lines: &[LyricLine], position: Duration) -> Option<Duration> {
    let next = layout_line(lines, position).map_or(0, |i| i + 1);
    lines.get(next).map(|l| l.start.saturating_sub(lead()).saturating_sub(position))
}

/// sizes go in 2 pt steps: every distinct size rasterizes its glyphs separately
fn quantize(size: f32) -> f32 {
    (size / 2.0).round() * 2.0
}

fn main_size(text: &str, emphasis: f32) -> f32 {
    if text == PAUSE { 16.0 } else { quantize(24.0 + 8.0 * emphasis) }
}

fn extra_size(emphasis: f32) -> f32 {
    quantize(16.0 + 4.0 * emphasis)
}

/// (galley, color, karaoke sweep: sung characters and their color)
type Block = Vec<(Arc<Galley>, Color32, Option<(f32, Color32)>)>;

impl View<'_> {
    fn extras(&self, idx: usize) -> impl Iterator<Item = &str> {
        [self.pronunciation, self.translation]
            .into_iter()
            .filter_map(move |lines| lyrics::shown_extra(&self.lines[idx].text, lines?.get(idx)?))
    }

    fn text(&self, idx: usize) -> &str {
        let text = self.lines[idx].text.as_str();
        if text.is_empty() {
            PAUSE
        } else {
            text
        }
    }

    /// Draws the view in `rect` and returns the animated line position.
    pub fn show(&self, ui: &mut egui::Ui, rect: egui::Rect, position: Duration, playing: bool) -> f32 {
        let ctx = ui.ctx().clone();
        // the word highlight follows the real timing; the layout moves a little ahead
        let sung_line = self.lines.iter().rposition(|l| l.start <= position);
        let target = layout_line(self.lines, position).unwrap_or(0);
        let karaoke = sung_line
            .filter(|_| self.karaoke)
            .and_then(|i| Some((i, self.lines[i].progress(position)?)));
        if playing {
            match karaoke {
                // the sweep moves every frame, but only while the line is being sung
                Some((_, p)) if !p.finished() => ctx.request_repaint(),
                // otherwise wake up right when the layout has to start moving
                _ => {
                    if let Some(wait) = next_change(self.lines, position) {
                        ctx.request_repaint_after(wait);
                    }
                }
            }
        }
        let id = egui::Id::new(("lyrics_pos", self.track));
        let pos = anim::value(&ctx, id, target as f32, anim::LYRICS);

        ui.allocate_rect(rect, egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let wrap = (rect.width() - 32.0).max(50.0);
        let accent = self.accent;
        let weak = ui.visuals().weak_text_color();
        let text_color = ui.visuals().text_color();

        let Some(lyrics::LineWindow { lo, hi, base }) = lyrics::line_window(self.lines.len(), pos, self.context) else {
            return pos;
        };
        // laid out uncolored (PLACEHOLDER) and tinted when painted, so the per-frame color fade reuses egui's galley cache
        let layout = |text: &str, size: f32| painter.layout_job(karaoke::centered_job(text, FontId::proportional(size), wrap));
        let blocks: Vec<Block> = (lo..=hi)
            .map(|idx| {
                let d = (idx as f32 - pos).abs();
                let emphasis = (1.0 - d).clamp(0.0, 1.0);
                let alpha = (1.0 - 0.2 * d).clamp(0.15, 1.0);
                let color = weak.lerp_to_gamma(accent, emphasis).gamma_multiply(alpha);
                let main = layout(self.text(idx), main_size(self.text(idx), emphasis));
                let mut galleys: Block = match karaoke {
                    Some((line, p)) if line == idx => {
                        let unsung = weak.lerp_to_gamma(text_color, emphasis).gamma_multiply(alpha);
                        vec![(main, unsung, Some((p.sung_chars, accent.gamma_multiply(alpha))))]
                    }
                    _ => vec![(main, color, None)],
                };
                let extra_color = weak.gamma_multiply(alpha);
                for extra in self.extras(idx) {
                    galleys.push((layout(extra, extra_size(emphasis)), extra_color, None));
                }
                galleys
            })
            .collect();
        let heights: Vec<f32> = blocks.iter().map(|g| g.iter().map(|(g, ..)| g.size().y).sum()).collect();

        // top of each block, relative to line floor(pos)
        let mut tops = vec![0.0f32; blocks.len()];
        for i in base + 1..blocks.len() {
            tops[i] = tops[i - 1] + heights[i - 1] + GAP;
        }
        for i in (0..base).rev() {
            tops[i] = tops[i + 1] - heights[i] - GAP;
        }
        let center_of = |i: usize| tops[i] + heights[i] / 2.0;
        let frac = pos - pos.floor();
        let anchor = if base + 1 < blocks.len() {
            center_of(base) + (center_of(base + 1) - center_of(base)) * frac
        } else {
            center_of(base)
        };
        let offset = rect.center().y - anchor;

        for (i, galleys) in blocks.into_iter().enumerate() {
            let mut y = tops[i] + offset;
            for (galley, color, sweep) in galleys {
                let size = galley.size();
                let at = karaoke::centered_pos(&galley, rect.center().x, y);
                match sweep {
                    Some((sung, accent)) => karaoke::paint_sweep(&painter, at, &galley, sung, color, accent),
                    None => painter.galley(at, galley, color),
                }
                y += size.y;
            }
        }
        if PREWARM && pos == target as f32 {
            self.prewarm(&painter, target, wrap);
        }
        pos
    }

    /// Lays out, without drawing, what the next line change will need: the next line and its
    /// extras at every size they pass through, and the line that scrolls into view at the
    /// bottom. egui keeps a galley cached while it's used every frame, so the change itself
    /// doesn't lay out (or rasterize glyphs for) anything new.
    fn prewarm(&self, painter: &egui::Painter, current: usize, wrap: f32) {
        let layout = |text: &str, size: f32| {
            let _ = painter.layout_job(karaoke::centered_job(text, FontId::proportional(size), wrap));
        };
        let next = current + 1;
        if next < self.lines.len() {
            let mut sizes: Vec<(f32, f32)> = (0..=8).map(|s| s as f32 / 8.0).map(|e| (main_size(self.text(next), e), extra_size(e))).collect();
            sizes.dedup();
            for (main, extra) in sizes {
                layout(self.text(next), main);
                for t in self.extras(next) {
                    layout(t, extra);
                }
            }
        }
        // the current line shrinks back to the base size as it leaves
        layout(self.text(current), main_size(self.text(current), 0.0));
        let entering = next + self.context;
        if entering < self.lines.len() {
            layout(self.text(entering), main_size(self.text(entering), 0.0));
            for t in self.extras(entering) {
                layout(t, extra_size(0.0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(starts_ms: &[u64]) -> Vec<LyricLine> {
        starts_ms.iter().map(|&ms| LyricLine::new(Duration::from_millis(ms), "a small paper boat".into())).collect()
    }

    #[test]
    fn layout_moves_ahead_of_the_voice() {
        let l = lines(&[1000, 3000, 3100]);
        let ms = Duration::from_millis;
        let lead = (anim::LYRICS_LEAD * 1000.0) as u64;
        assert_eq!(layout_line(&l, ms(0)), None);
        assert_eq!(layout_line(&l, ms(1000 - lead - 1)), None);
        assert_eq!(layout_line(&l, ms(1000 - lead)), Some(0));
        assert_eq!(layout_line(&l, ms(2000)), Some(0));
        // close lines: the lead reaches both at once
        assert_eq!(layout_line(&l, ms(3000 - lead)), Some(1));
        assert_eq!(layout_line(&l, ms(3000)), Some(2));
        assert_eq!(layout_line(&[], ms(3000)), None);
    }

    #[test]
    fn wakes_up_lead_before_the_next_line() {
        let l = lines(&[1000, 3000]);
        let ms = Duration::from_millis;
        let lead = (anim::LYRICS_LEAD * 1000.0) as u64;
        assert_eq!(next_change(&l, ms(0)), Some(ms(1000 - lead)));
        assert_eq!(next_change(&l, ms(2000)), Some(ms(3000 - lead - 2000)));
        // inside the lead window of the last line: nothing left to wake up for
        assert_eq!(next_change(&l, ms(2950)), None);
    }
}
