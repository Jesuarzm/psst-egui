//! What the lyrics view shows instead of lyrics, in the same style: a note and a short
//! sentence, large and centered.

use eframe::egui::{self, RichText};
use psst_backend::lyrics::{Miss, Outcome};

/// Kept as data and translated at draw time, so a UI language switch applies immediately.
#[derive(Clone, Copy, PartialEq)]
pub enum LyricsStatus {
    NothingPlaying,
    Loading,
    Instrumental,
    NotFound,
    /// no source could be asked
    Failed,
    /// the user turned every source off
    SourcesOff,
    /// no connection: loaded as soon as it is back
    Offline,
}

impl LyricsStatus {
    fn text(self) -> std::borrow::Cow<'static, str> {
        match self {
            LyricsStatus::NothingPlaying => t!("lyrics.nothing_playing"),
            LyricsStatus::Loading => t!("lyrics.loading"),
            LyricsStatus::Instrumental => t!("lyrics.instrumental"),
            LyricsStatus::NotFound => t!("lyrics.not_found"),
            LyricsStatus::Failed => t!("lyrics.failed"),
            LyricsStatus::SourcesOff => t!("lyrics.sources_off"),
            LyricsStatus::Offline => t!("lyrics.offline"),
        }
    }
}

/// A few words; the whole error is in the log.
fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::NotFound => t!("lyrics.outcome_not_found").to_string(),
        Outcome::NoAnswer => t!("lyrics.outcome_no_answer").to_string(),
        Outcome::Paused => t!("lyrics.outcome_paused").to_string(),
        Outcome::Failed(e) => match e.strip_prefix("HTTP ") {
            Some(code) => t!("lyrics.outcome_http", code = code).to_string(),
            None => t!("lyrics.outcome_failed").to_string(),
        },
    }
}

/// Returns whether "Retry" was pressed.
pub fn show(ui: &mut egui::Ui, status: LyricsStatus, miss: &Miss) -> bool {
    let mut retry = false;
    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.add_space(ui.available_height() * 0.32);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("♪").size(32.0).weak());
            ui.add_space(6.0);
            ui.label(RichText::new(status.text()).size(28.0).weak());
            let note = match status {
                LyricsStatus::Offline => Some(t!("lyrics.offline_note")),
                LyricsStatus::SourcesOff => Some(t!("lyrics.sources_off_note")),
                _ => None,
            };
            if let Some(note) = note {
                ui.add_space(6.0);
                ui.label(RichText::new(note).weak());
            }
            ui.add_space(14.0);
            if miss.retryable() && ui.button(t!("common.retry")).clicked() {
                retry = true;
            }
            if miss.sources.is_empty() {
                return;
            }
            let id = ui.id().with("lyrics_details");
            let open: bool = ui.data(|d| d.get_temp(id)).unwrap_or(false);
            let label = format!("{} {}", t!("lyrics.details"), if open { "⏶" } else { "⏷" });
            ui.add_space(4.0);
            if ui.add(egui::Button::new(RichText::new(label).small().weak()).frame(false)).clicked() {
                ui.data_mut(|d| d.insert_temp(id, !open));
            }
            if open {
                for (source, outcome) in &miss.sources {
                    ui.label(RichText::new(format!("{}: {}", source.label(), outcome_text(outcome))).small().weak());
                }
            }
        });
    });
    retry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_short() {
        let dns = Outcome::Failed("error sending request: error trying to connect: dns error: failed to lookup address information".into());
        assert!(outcome_text(&dns).len() < 30);
        assert!(outcome_text(&Outcome::Failed("HTTP 500".into())).contains("500"));
    }
}
