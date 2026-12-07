//! Drawing of the word-by-word highlight on the current lyric line.

use std::sync::Arc;

use eframe::egui::{
    self,
    text::{CCursor, LayoutJob, TextFormat},
    Color32, FontId, Galley, Pos2, Rect,
};

/// Galley-relative rectangles covering the first `sung` characters, one per row: whole rows
/// before the current one, then the current row up to a point inside the current character.
pub fn sweep_rects(galley: &Galley, sung: f32) -> Vec<Rect> {
    let total = galley.text().chars().count();
    if !(sung > 0.0) || total == 0 || galley.rows.is_empty() {
        return Vec::new();
    }
    let sung = sung.min(total as f32);
    let whole = sung.floor() as usize;
    let frac = sung - whole as f32;
    // at a wrap point the cursor belongs to the start of the next row, not the end of this one
    let at = |index: usize| galley.from_ccursor(CCursor { index, prefer_next_row: true });
    let cursor = at(whole);
    let row = cursor.rcursor.row.min(galley.rows.len() - 1);
    let row_rect = galley.rows[row].rect;
    let x0 = galley.pos_from_cursor(&cursor).min.x;
    let x = if frac > 0.0 && whole < total {
        let next = at(whole + 1);
        let x1 = if next.rcursor.row == row { galley.pos_from_cursor(&next).min.x } else { row_rect.max.x };
        x0 + (x1 - x0) * frac
    } else {
        x0
    };
    let mut rects: Vec<Rect> = galley.rows[..row].iter().map(|r| r.rect).collect();
    if x > row_rect.min.x {
        rects.push(Rect::from_min_max(row_rect.min, egui::pos2(x.min(row_rect.max.x), row_rect.max.y)));
    }
    rects
}

/// Animated mode: the line in `base`, and over it the sung part in `accent`, clipped.
/// `galley` must be laid out with `Color32::PLACEHOLDER` so both colors apply.
pub fn paint_sweep(painter: &egui::Painter, pos: Pos2, galley: &Arc<Galley>, sung: f32, base: Color32, accent: Color32) {
    painter.galley(pos, galley.clone(), base);
    for rect in sweep_rects(galley, sung) {
        // a pixel of slack vertically so descenders and accents aren't shaved off
        let clip = rect.translate(pos.to_vec2()).expand2(egui::vec2(0.0, 2.0));
        painter.with_clip_rect(clip).galley(pos, galley.clone(), accent);
    }
}

/// Fast mode: the words that have started in `sung`, the rest in `rest`.
pub fn word_job(text: &str, started_chars: usize, font: FontId, sung: Color32, rest: Color32) -> LayoutJob {
    let split = text.char_indices().nth(started_chars).map_or(text.len(), |(byte, _)| byte);
    let mut job = LayoutJob::default();
    job.append(&text[..split], 0.0, TextFormat::simple(font.clone(), sung));
    job.append(&text[split..], 0.0, TextFormat::simple(font, rest));
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(text: &str, wrap: f32) -> Arc<Galley> {
        let ctx = egui::Context::default();
        let mut galley = None;
        let _ = ctx.run(Default::default(), |ctx| {
            galley = Some(ctx.fonts(|f| f.layout(text.to_string(), FontId::proportional(20.0), Color32::PLACEHOLDER, wrap)));
        });
        galley.unwrap()
    }

    #[test]
    fn sweep_single_row() {
        let g = layout("Paper boats", f32::INFINITY);
        assert!(sweep_rects(&g, 0.0).is_empty());
        assert!(sweep_rects(&g, f32::NAN).is_empty());
        let half = sweep_rects(&g, 5.5);
        assert_eq!(half.len(), 1);
        let x5 = g.pos_from_ccursor(CCursor::new(5)).min.x;
        let x6 = g.pos_from_ccursor(CCursor::new(6)).min.x;
        assert!((half[0].max.x - (x5 + x6) / 2.0).abs() < 0.01);
        // the end and beyond cover the whole row
        let full = sweep_rects(&g, 100.0);
        assert_eq!(full.len(), 1);
        assert!((full[0].max.x - g.rows[0].rect.max.x).abs() < 0.01);
        // monotonic
        let mut prev = 0.0;
        for i in 0..=22 {
            let x = sweep_rects(&g, i as f32 / 2.0).last().map_or(0.0, |r| r.max.x);
            assert!(x >= prev - 0.01, "sweep went back at {i}");
            prev = x;
        }
    }

    #[test]
    fn sweep_wrapped_rows_and_cjk() {
        let g = layout("Lanterns over the quiet water tonight", 120.0);
        assert!(g.rows.len() >= 2, "test text should wrap");
        let first_row_chars = g.rows[0].glyphs.len();
        // just past the wrap point: first row whole, a sliver of the second
        let rects = sweep_rects(&g, first_row_chars as f32 + 0.5);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], g.rows[0].rect);
        assert!(rects[1].max.x > g.rows[1].rect.min.x);
        assert!(rects[1].min.y >= g.rows[0].rect.max.y - 0.01);
        // everything sung: all rows
        assert_eq!(sweep_rects(&g, 1e6).len(), g.rows.len());

        let cjk = layout("今日は晴れ", f32::INFINITY);
        let r = sweep_rects(&cjk, 2.0);
        let x2 = cjk.pos_from_ccursor(CCursor::new(2)).min.x;
        assert!((r[0].max.x - x2).abs() < 0.01);
    }

    #[test]
    fn word_job_splits_on_characters() {
        let job = word_job("día de sol", 4, FontId::proportional(20.0), Color32::RED, Color32::GRAY);
        assert_eq!(job.text, "día de sol");
        assert_eq!(&job.text[job.sections[0].byte_range.clone()], "día ");
        assert_eq!(&job.text[job.sections[1].byte_range.clone()], "de sol");
        let all = word_job("abc", 99, FontId::proportional(20.0), Color32::RED, Color32::GRAY);
        assert_eq!(&all.text[all.sections[0].byte_range.clone()], "abc");
    }
}
