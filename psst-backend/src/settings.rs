use std::env;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub translate_lang: String,
    pub translations_visible: bool,
    pub pronunciation_visible: bool,
    pub ui_scale: f32,
    pub now_playing_panel: bool,
    pub volume: Option<f64>,
    pub window_size: Option<[f32; 2]>,
    pub window_pos: Option<[f32; 2]>,
    pub window_maximized: bool,
    pub last_playlist_uri: Option<String>,
    pub theme_source: String,
    /// `false` = bajo demanda: al cambiar de canción solo se muestra gratis lo que está en caché.
    pub translate_auto: bool,
    /// "deepl" o "libretranslate"
    pub translate_provider: String,
    /// si se acaba la cuota del principal, usar el otro
    pub translate_fallback: bool,
    /// `false` = modo Rápido (sin transiciones), `true` = Animado
    pub animations: bool,
    /// "auto" (from LC_ALL / LC_MESSAGES / LANG), "en" or "es"
    pub ui_language: String,
    /// karaoke-style highlight of the word being sung in synced lyrics
    pub karaoke_words: bool,
    /// keep looking for lyrics timed by word when the first ones found are only timed by line
    pub prefer_word_sync: bool,
    /// lyric lines on each side of the current one; 0 = automatic
    pub lyrics_context: u8,
    /// every lyrics source, in the user's order (see `lyrics::choices_from_settings`)
    pub lyrics_sources: Vec<String>,
    /// the ones turned off
    pub lyrics_sources_off: Vec<String>,
    /// base URL of another LyricsPlus instance
    pub lyricsplus_url: Option<String>,
    /// sidebar order: "spotify", "recent" or "custom" (see `playlist_order::SortMode`)
    pub playlist_sort: String,
    /// sidebar shows only the covers
    pub playlists_compact: bool,
}

pub const UI_LANGUAGES: [&str; 2] = ["en", "es"];

/// POSIX precedence: the first non-empty of LC_ALL, LC_MESSAGES, LANG decides;
/// its language part (`es` in `es_AR.UTF-8`) picks a UI language, English otherwise.
fn locale_from_env(lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>) -> &'static str {
    let value = [lc_all, lc_messages, lang].into_iter().flatten().find(|v| !v.is_empty()).unwrap_or("");
    let language = value.split(['_', '.', '@']).next().unwrap_or("").to_ascii_lowercase();
    UI_LANGUAGES.into_iter().find(|code| *code == language).unwrap_or("en")
}

/// Maps the `ui_language` setting to a locale code known to `locales/`.
pub fn resolve_ui_language(setting: &str) -> &'static str {
    match UI_LANGUAGES.into_iter().find(|code| *code == setting) {
        Some(code) => code,
        None => {
            let get = |k| env::var(k).ok();
            let (a, m, l) = (get("LC_ALL"), get("LC_MESSAGES"), get("LANG"));
            locale_from_env(a.as_deref(), m.as_deref(), l.as_deref())
        }
    }
}

/// Sets the process-wide locale used by `t!` in every crate.
pub fn apply_ui_language(setting: &str) {
    rust_i18n::set_locale(resolve_ui_language(setting));
}

pub const DEFAULT_UI_SCALE: f32 = 1.25;
pub const MIN_UI_SCALE: f32 = 0.8;
pub const MAX_UI_SCALE: f32 = 2.0;
pub const UI_SCALE_STEP: f32 = 0.1;

pub fn clamp_ui_scale(scale: f32) -> f32 {
    if !scale.is_finite() {
        return DEFAULT_UI_SCALE;
    }
    ((scale / UI_SCALE_STEP).round() * UI_SCALE_STEP).clamp(MIN_UI_SCALE, MAX_UI_SCALE)
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            translate_lang: "ES".to_string(),
            translations_visible: false,
            pronunciation_visible: false,
            ui_scale: DEFAULT_UI_SCALE,
            now_playing_panel: false,
            volume: None,
            window_size: None,
            window_pos: None,
            window_maximized: false,
            last_playlist_uri: None,
            theme_source: "dms".to_string(),
            translate_auto: false,
            translate_provider: "deepl".to_string(),
            translate_fallback: false,
            animations: false,
            ui_language: "auto".to_string(),
            karaoke_words: true,
            prefer_word_sync: true,
            lyrics_context: 0,
            lyrics_sources: Vec::new(),
            lyrics_sources_off: Vec::new(),
            lyricsplus_url: None,
            playlist_sort: "recent".to_string(),
            playlists_compact: false,
        }
    }
}

fn settings_path() -> String {
    let dir = format!("{}/.cache/psst-tui", env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}/settings.json")
}

pub fn load() -> Settings {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save(settings: &Settings) {
    if let Ok(json) = serde_json::to_string(settings) {
        let _ = std::fs::write(settings_path(), json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_locale_detection() {
        assert_eq!(locale_from_env(None, None, Some("es_AR.UTF-8")), "es");
        assert_eq!(locale_from_env(None, None, Some("en_US.UTF-8")), "en");
        assert_eq!(locale_from_env(None, Some("es_ES.UTF-8"), Some("en_US.UTF-8")), "es");
        assert_eq!(locale_from_env(Some("en_GB.UTF-8"), Some("es_ES.UTF-8"), None), "en");
        assert_eq!(locale_from_env(Some(""), None, Some("es_MX")), "es");
        assert_eq!(locale_from_env(None, None, Some("C")), "en");
        assert_eq!(locale_from_env(None, None, None), "en");
        assert_eq!(locale_from_env(None, None, Some("es")), "es");
        assert_eq!(locale_from_env(None, None, Some("fr_FR.UTF-8")), "en");
    }

    #[test]
    fn explicit_setting_wins() {
        assert_eq!(resolve_ui_language("en"), "en");
        assert_eq!(resolve_ui_language("es"), "es");
    }
}
