//! Animated mode timing. All durations live here, in seconds, so they can be tuned in one
//! place; Fast mode never calls into this module.

use eframe::egui;

/// side panel slide and other egui built-ins (`Style::animation_time`)
pub const PANEL: f32 = 0.18;
/// toast and settings page fade-in
pub const FADE: f32 = 0.18;
/// large cover crossfade
pub const COVER: Tween = Tween { time: 0.20, ease: ease_out, snap_beyond: f32::INFINITY };
/// lyric line change in the synced view (scroll, size and opacity together); a seek that
/// moves more than one line jumps straight to the new line instead of scrolling through
pub const LYRICS: Tween = Tween { time: 0.16, ease: ease_out_quart, snap_beyond: 1.0 };
/// how early the lyric line change starts, so it has settled when the voice comes in;
/// the word-by-word highlight keeps the real timing
pub const LYRICS_LEAD: f32 = 0.15;
/// settings page slide distance, in points
pub const PAGE_SLIDE: f32 = 12.0;

/// How a value moves to a new target.
#[derive(Clone, Copy)]
pub struct Tween {
    /// duration, in seconds
    pub time: f32,
    /// maps 0..1 elapsed time to 0..1 progress
    pub ease: fn(f32) -> f32,
    /// target changes larger than this jump instead of animating
    pub snap_beyond: f32,
}

/// Cubic ease-out: fast at the start, slowing down at the end.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Quartic ease-out: like [`ease_out`] but more front-loaded (80% of the way in the first third).
pub fn ease_out_quart(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

/// 0..1 towards `on`, eased; repaints every frame while moving.
pub fn toggle(ctx: &egui::Context, id: egui::Id, on: bool, time: f32) -> f32 {
    ctx.animate_bool_with_time_and_easing(id, on, time, egui::emath::easing::cubic_out)
}

#[derive(Clone, Copy)]
struct Eased {
    from: f32,
    to: f32,
    start: f64,
}

impl Eased {
    fn settled(target: f32) -> Self {
        Eased { from: target, to: target, start: f64::NEG_INFINITY }
    }

    /// 0..1 of the duration elapsed at `now`
    fn progress(&self, tween: &Tween, now: f64) -> f32 {
        let t = if tween.time > 0.0 { ((now - self.start) / tween.time as f64) as f32 } else { 1.0 };
        t.clamp(0.0, 1.0)
    }

    fn at(&self, tween: &Tween, now: f64) -> f32 {
        self.from + (self.to - self.from) * (tween.ease)(self.progress(tween, now))
    }

    /// Heads for `target` from wherever the animation is at `now`, or jumps there when the
    /// target moved more than `snap_beyond`.
    fn retarget(self, tween: &Tween, target: f32, now: f64) -> Self {
        if self.to == target {
            self
        } else if (target - self.to).abs() > tween.snap_beyond {
            Eased::settled(target)
        } else {
            Eased { from: self.at(tween, now), to: target, start: now }
        }
    }
}

/// Like `Context::animate_value_with_time` but eased. The first call returns `target`;
/// a new target restarts from the current value, so interrupted animations stay continuous.
pub fn value(ctx: &egui::Context, id: egui::Id, target: f32, tween: Tween) -> f32 {
    let (now, half_frame) = ctx.input(|i| (i.time, i.predicted_dt as f64 / 2.0));
    // evaluated half a frame ahead: the frame is shown around then
    let shown = now + half_frame;
    let anim = ctx.data_mut(|d| {
        let anim = d.get_temp_mut_or_insert_with(id, || Eased::settled(target));
        *anim = anim.retarget(&tween, target, now);
        *anim
    });
    if anim.progress(&tween, shown) < 1.0 {
        ctx.request_repaint();
        anim.at(&tween, shown)
    } else {
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ease_out_shape() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert_eq!(ease_out(-1.0), 0.0);
        assert_eq!(ease_out(2.0), 1.0);
        // front-loaded: more than half the distance in the first third
        assert!(ease_out(1.0 / 3.0) > 0.6);
        let mut prev = 0.0;
        for i in 1..=20 {
            let v = ease_out(i as f32 / 20.0);
            assert!(v >= prev);
            prev = v;
        }
        assert_eq!(ease_out_quart(0.0), 0.0);
        assert_eq!(ease_out_quart(1.0), 1.0);
        assert!(ease_out_quart(1.0 / 3.0) > ease_out(1.0 / 3.0));
    }

    #[test]
    fn retarget_animates_one_line_and_snaps_seeks() {
        let tween = LYRICS;
        let still = Eased::settled(3.0);
        // next line: animates from 3 to 4 over `time`
        let a = still.retarget(&tween, 4.0, 10.0);
        assert_eq!(a.at(&tween, 10.0), 3.0);
        assert!(a.at(&tween, 10.0 + tween.time as f64 / 2.0) > 3.5);
        assert_eq!(a.at(&tween, 10.0 + tween.time as f64), 4.0);
        // a second change mid-way continues from where it is, no jump back
        let mid = 10.0 + tween.time as f64 / 4.0;
        let b = a.retarget(&tween, 5.0, mid);
        assert_eq!(b.at(&tween, mid), a.at(&tween, mid));
        // a seek several lines away lands directly
        let c = still.retarget(&tween, 12.0, 10.0);
        assert_eq!(c.at(&tween, 10.0), 12.0);
        let back = still.retarget(&tween, 0.0, 10.0);
        assert_eq!(back.at(&tween, 10.0), 0.0);
        // same target: untouched
        assert_eq!(a.retarget(&tween, 4.0, 11.0).start, a.start);
    }
}
