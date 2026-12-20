use std::{
    collections::HashMap,
    env,
    sync::{Mutex, OnceLock},
};

use crate::lyrics::{has_letters, SourceTranslation};
use serde::{Deserialize, Serialize};

use crate::config;

pub const LANGUAGES: &[(&str, &str)] = &[
    ("ES", "Español"),
    ("EN-US", "English"),
    ("PT-BR", "Português"),
    ("FR", "Français"),
    ("DE", "Deutsch"),
    ("IT", "Italiano"),
    ("JA", "日本語"),
    ("KO", "한국어"),
    ("ZH", "中文"),
    ("RU", "Русский"),
];

pub fn language_name(code: &str) -> &str {
    LANGUAGES.iter().find(|(c, _)| *c == code).map_or(code, |(_, n)| n)
}

pub fn deepl_api_key() -> Option<String> {
    config::get_string("deepl_api_key").filter(|k| !k.trim().is_empty())
}

pub fn set_deepl_api_key(key: &str) {
    config::set_value("deepl_api_key", Some(serde_json::Value::String(key.trim().to_string())));
}

pub fn clear_deepl_api_key() {
    config::set_value("deepl_api_key", None);
}

pub fn libretranslate_url() -> Option<String> {
    config::get_string("libretranslate_url")
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
}

pub fn libretranslate_api_key() -> Option<String> {
    config::get_string("libretranslate_api_key").filter(|k| !k.trim().is_empty())
}

/// `key` vacía = sin API key (instancias propias o abiertas).
pub fn set_libretranslate(url: &str, key: &str) {
    config::set_value("libretranslate_url", Some(serde_json::Value::String(url.trim().to_string())));
    let key = key.trim();
    config::set_value(
        "libretranslate_api_key",
        (!key.is_empty()).then(|| serde_json::Value::String(key.to_string())),
    );
}

pub fn clear_libretranslate() {
    config::set_value("libretranslate_url", None);
    config::set_value("libretranslate_api_key", None);
}

// --- proveedores -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    DeepL,
    LibreTranslate,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::DeepL, Provider::LibreTranslate];

    pub fn label(self) -> &'static str {
        match self {
            Provider::DeepL => "DeepL",
            Provider::LibreTranslate => "LibreTranslate",
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Provider::DeepL => "deepl",
            Provider::LibreTranslate => "libretranslate",
        }
    }

    pub fn from_setting(value: &str) -> Self {
        match value {
            "libretranslate" => Provider::LibreTranslate,
            _ => Provider::DeepL,
        }
    }

    fn other(self) -> Self {
        match self {
            Provider::DeepL => Provider::LibreTranslate,
            Provider::LibreTranslate => Provider::DeepL,
        }
    }

    pub fn configured(self) -> bool {
        match self {
            Provider::DeepL => deepl_api_key().is_some(),
            Provider::LibreTranslate => libretranslate_url().is_some(),
        }
    }
}

/// Proveedor principal y si se usa el otro cuando se acaba la cuota.
#[derive(Clone, Copy)]
pub struct Options {
    pub primary: Provider,
    pub fallback: bool,
}

enum ProviderError {
    /// sin cuota o con límite de pedidos: se puede probar el otro proveedor
    Quota(String),
    NotConfigured(String),
    Other(String),
}

impl ProviderError {
    fn message(self) -> String {
        match self {
            ProviderError::Quota(m) | ProviderError::NotConfigured(m) | ProviderError::Other(m) => m,
        }
    }
}

#[derive(Serialize)]
struct DeepLRequest<'a> {
    text: &'a [String],
    target_lang: &'a str,
}

#[derive(Deserialize)]
struct DeepLResponse {
    translations: Vec<DeepLTranslation>,
}

#[derive(Deserialize)]
struct DeepLTranslation {
    text: String,
}

/// Las keys del plan Free terminan en ":fx" y usan el subdominio `api-free`.
fn deepl_endpoint(api_key: &str) -> &'static str {
    if api_key.trim().ends_with(":fx") {
        "https://api-free.deepl.com/v2/translate"
    } else {
        "https://api.deepl.com/v2/translate"
    }
}

/// Traduce en lotes de 50, el máximo de DeepL por request.
fn translate_deepl(lines: &[String], target_lang: &str) -> Result<Vec<String>, ProviderError> {
    let api_key = deepl_api_key()
        .ok_or_else(|| ProviderError::NotConfigured(t!("backend.deepl_missing_key").to_string()))?;
    let client = reqwest::blocking::Client::new();
    let mut out = Vec::with_capacity(lines.len());
    for chunk in lines.chunks(50) {
        let body = DeepLRequest { text: chunk, target_lang };
        let response = client
            .post(deepl_endpoint(&api_key))
            .header("Authorization", format!("DeepL-Auth-Key {api_key}"))
            .json(&body)
            .send()
            .map_err(|e| ProviderError::Other(e.to_string()))?;
        let status = response.status();
        // DeepL responde 456 cuando se acaba la cuota del mes
        if status.as_u16() == 456 {
            return Err(ProviderError::Quota(t!("backend.deepl_quota").to_string()));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::Quota(t!("backend.deepl_too_many").to_string()));
        }
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            return Err(ProviderError::Other(t!("backend.deepl_status", status = status, body = text).to_string()));
        }
        let parsed: DeepLResponse = response.json().map_err(|e| ProviderError::Other(e.to_string()))?;
        out.extend(parsed.translations.into_iter().map(|t| t.text));
    }
    Ok(out)
}

#[derive(Serialize)]
struct LibreRequest<'a> {
    q: &'a [String],
    source: &'a str,
    target: &'a str,
    format: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<&'a str>,
}

#[derive(Deserialize)]
struct LibreResponse {
    #[serde(rename = "translatedText")]
    translated_text: Vec<String>,
}

/// LibreTranslate usa códigos en minúscula y sin región ("EN-US" → "en").
fn libre_code(target_lang: &str) -> String {
    target_lang.split('-').next().unwrap_or(target_lang).to_lowercase()
}

fn translate_libre(lines: &[String], target_lang: &str) -> Result<Vec<String>, ProviderError> {
    let url = libretranslate_url()
        .ok_or_else(|| ProviderError::NotConfigured(t!("backend.libre_missing_url").to_string()))?;
    let api_key = libretranslate_api_key();
    let target = libre_code(target_lang);
    let client = reqwest::blocking::Client::new();
    let mut out = Vec::with_capacity(lines.len());
    for chunk in lines.chunks(50) {
        let body = LibreRequest { q: chunk, source: "auto", target: &target, format: "text", api_key: api_key.as_deref() };
        let response = client
            .post(format!("{url}/translate"))
            .json(&body)
            .send()
            .map_err(|e| ProviderError::Other(format!("LibreTranslate: {e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::Quota(t!("backend.libre_too_many").to_string()));
        }
        if !status.is_success() {
            let text = response.text().unwrap_or_default();
            return Err(ProviderError::Other(t!("backend.libre_status", status = status, body = text).to_string()));
        }
        let parsed: LibreResponse = response.json().map_err(|e| ProviderError::Other(e.to_string()))?;
        if parsed.translated_text.len() != chunk.len() {
            return Err(ProviderError::Other(t!("backend.libre_line_count").to_string()));
        }
        out.extend(parsed.translated_text);
    }
    Ok(out)
}

fn translate_with(provider: Provider, lines: &[String], target_lang: &str) -> Result<Vec<String>, ProviderError> {
    match provider {
        Provider::DeepL => translate_deepl(lines, target_lang),
        Provider::LibreTranslate => translate_libre(lines, target_lang),
    }
}

/// Prueba el principal y, si se quedó sin cuota (o no está configurado) y
/// el respaldo está activo, el otro. Devuelve quién tradujo y si fue respaldo.
fn translate_chain(lines: &[String], target_lang: &str, options: Options) -> Result<(Vec<String>, Provider, Option<String>), String> {
    match translate_with(options.primary, lines, target_lang) {
        Ok(out) => Ok((out, options.primary, None)),
        Err(err @ (ProviderError::Quota(_) | ProviderError::NotConfigured(_)))
            if options.fallback && options.primary.other().configured() =>
        {
            let reason = err.message();
            let other = options.primary.other();
            translate_with(other, lines, target_lang)
                .map(|out| (out, other, Some(reason.clone())))
                .map_err(|e| format!("{reason}; {}", e.message()))
        }
        Err(err) => Err(err.message()),
    }
}

// --- cachés ------------------------------------------------------------------

fn cache_dir() -> String {
    let dir = format!("{}/.cache/psst-tui", env::var("HOME").unwrap_or_default());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn load_json<T: serde::de::DeserializeOwned + Default>(path: &str) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Caché viejo por canción (`"<uri>:<LANG>"` → líneas): solo se lee.
fn song_cache() -> &'static HashMap<String, Vec<String>> {
    static CACHE: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    CACHE.get_or_init(|| load_json(&format!("{}/lyrics-translations.json", cache_dir())))
}

/// Caché por línea entre canciones: `"<LANG>\u{1f}<línea>"` → traducción.
fn line_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(load_json(&format!("{}/lyrics-line-translations.json", cache_dir()))))
}

fn persist_line_cache(cache: &HashMap<String, String>) {
    let Ok(json) = serde_json::to_string(cache) else { return };
    let path = format!("{}/lyrics-line-translations.json", cache_dir());
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn line_key(target_lang: &str, line: &str) -> String {
    format!("{target_lang}\u{1f}{line}")
}

/// Idioma de whatlang que corresponde a un código de destino de DeepL.
fn whatlang_of(target_lang: &str) -> Option<whatlang::Lang> {
    use whatlang::Lang;
    Some(match target_lang.split('-').next()? {
        "ES" => Lang::Spa,
        "EN" => Lang::Eng,
        "PT" => Lang::Por,
        "FR" => Lang::Fra,
        "DE" => Lang::Deu,
        "IT" => Lang::Ita,
        "JA" => Lang::Jpn,
        "KO" => Lang::Kor,
        "ZH" => Lang::Cmn,
        "RU" => Lang::Rus,
        _ => return None,
    })
}

/// Mínimo de letras para confiar en la detección; con menos se traduce igual.
const MIN_DETECT_CHARS: usize = 80;
const MIN_DETECT_CONFIDENCE: f64 = 0.5;

/// La letra entera ya está en el idioma de destino. Ante la duda, `false` (se traduce).
pub fn already_in_target(lines: &[String], target_lang: &str) -> bool {
    let Some(target) = whatlang_of(target_lang) else {
        return false;
    };
    let text = lines.join("\n");
    if text.chars().filter(|c| c.is_alphabetic()).count() < MIN_DETECT_CHARS {
        return false;
    }
    let allowlist = LANGUAGES.iter().filter_map(|(code, _)| whatlang_of(code)).collect();
    whatlang::Detector::with_allowlist(allowlist)
        .detect(&text)
        .is_some_and(|info| info.lang() == target && info.confidence() >= MIN_DETECT_CONFIDENCE)
}

/// Líneas con letras, sin repetir (los coros se mandan una sola vez).
fn unique_lines(lines: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| has_letters(l) && seen.insert(*l))
        .map(str::to_string)
        .collect()
}

/// Traducción de una letra, línea a línea (vacía donde no hace falta).
pub struct Translation {
    pub lines: Vec<String>,
    pub origin: Origin,
}

/// Where a translation came from. Only `Provider` spends quota.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    /// the lyrics are already in the target language
    AlreadyInTarget,
    /// it came with the lyrics
    LyricsSource,
    /// translated some other time
    Saved,
    /// asked for now; `fallback_reason`: why the secondary provider did it
    Provider { provider: Provider, fallback_reason: Option<String> },
}

/// How well a language tag from a lyrics source serves a target language: 2 the same
/// variant (or none given), 1 another variant, `None` another language or a romanization.
fn language_match(tag: &str, target_lang: &str) -> Option<u8> {
    let tag = tag.trim().to_lowercase().replace('_', "-");
    let target = target_lang.to_lowercase();
    let mut parts = tag.split('-');
    let (language, variants) = (parts.next()?, parts.collect::<Vec<_>>());
    let (wanted, wanted_variant) = target.split_once('-').unwrap_or((&target, ""));
    if language != wanted || variants.contains(&"latn") {
        return None;
    }
    // "ZH" is simplified Chinese for the translation providers
    let other_variant = match wanted {
        "zh" => variants.iter().any(|v| matches!(*v, "hant" | "tw" | "hk" | "mo")),
        _ => !wanted_variant.is_empty() && !variants.is_empty() && !variants.contains(&wanted_variant),
    };
    Some(if other_variant { 1 } else { 2 })
}

/// The translation into `target_lang` that came with the lyrics, if it covers at least half
/// of the lines with letters (sources leave out lines that stay the same, such as the English
/// ones of a song in another language). `saved` fills the gaps, for free.
fn from_lyrics_source(
    original_lines: &[String],
    translations: &[SourceTranslation],
    target_lang: &str,
    saved: impl Fn(&str) -> Option<String>,
) -> Option<Vec<String>> {
    let wanted: Vec<usize> = (0..original_lines.len()).filter(|&i| has_letters(&original_lines[i])).collect();
    let covered = |t: &SourceTranslation| wanted.iter().filter(|&&i| t.lines.get(i).is_some_and(|l| has_letters(l))).count();
    let (_, count, best) = translations
        .iter()
        .filter(|t| t.lines.len() == original_lines.len())
        .filter_map(|t| Some((language_match(&t.lang, target_lang)?, covered(t), t)))
        .filter(|(_, count, _)| *count > 0 && count * 2 >= wanted.len())
        .max_by_key(|(quality, count, _)| (*quality, *count))?;
    let mut lines = vec![String::new(); original_lines.len()];
    for &i in &wanted {
        let own = Some(best.lines[i].trim()).filter(|l| has_letters(l)).map(str::to_string);
        lines[i] = own.or_else(|| saved(original_lines[i].trim())).unwrap_or_default();
    }
    log::debug!("translation from the lyrics source: {count} of {} lines", wanted.len());
    Some(lines)
}

fn map_lines(original_lines: &[String], by_line: &HashMap<String, String>) -> Vec<String> {
    original_lines
        .iter()
        .map(|l| by_line.get(l.trim()).cloned().unwrap_or_default())
        .collect()
}

/// A translation that costs nothing: not needed, sent by the lyrics source, or saved from
/// another time, in that order. `None` if a line would be missing.
pub fn free_translation(
    track_uri: &str,
    target_lang: &str,
    original_lines: &[String],
    from_source: &[SourceTranslation],
) -> Option<Translation> {
    if already_in_target(original_lines, target_lang) {
        return Some(Translation { lines: vec![String::new(); original_lines.len()], origin: Origin::AlreadyInTarget });
    }
    let saved = |line: &str| line_cache().lock().unwrap().get(&line_key(target_lang, line)).cloned();
    if let Some(lines) = from_lyrics_source(original_lines, from_source, target_lang, saved) {
        return Some(Translation { lines, origin: Origin::LyricsSource });
    }
    let from_cache = |lines| Translation { lines, origin: Origin::Saved };
    if let Some(cached) = song_cache().get(&format!("{track_uri}:{target_lang}")) {
        // saved before runs of pauses were shown as one, and maybe for another source's lyrics
        let cached = crate::lyrics::collapse_pauses(cached);
        if cached.len() == original_lines.len() {
            return Some(from_cache(cached));
        }
    }
    let cache = line_cache().lock().unwrap();
    let mut by_line = HashMap::new();
    for line in unique_lines(original_lines) {
        let translated = cache.get(&line_key(target_lang, &line))?;
        by_line.insert(line, translated.clone());
    }
    Some(from_cache(map_lines(original_lines, &by_line)))
}

/// The free translation if there is one; otherwise asks the provider, only for the lines not saved.
pub fn translate_lyrics(
    track_uri: &str,
    target_lang: &str,
    original_lines: &[String],
    from_source: &[SourceTranslation],
    options: Options,
) -> Result<Translation, String> {
    if let Some(free) = free_translation(track_uri, target_lang, original_lines, from_source) {
        return Ok(free);
    }
    let unique = unique_lines(original_lines);
    let mut by_line = HashMap::new();
    let mut missing = Vec::new();
    {
        let cache = line_cache().lock().unwrap();
        for line in unique {
            match cache.get(&line_key(target_lang, &line)) {
                Some(t) => {
                    by_line.insert(line, t.clone());
                }
                None => missing.push(line),
            }
        }
    }
    let (translated, provider, fallback_reason) = translate_chain(&missing, target_lang, options)?;
    {
        let mut cache = line_cache().lock().unwrap();
        for (line, t) in missing.into_iter().zip(translated) {
            cache.insert(line_key(target_lang, &line), t.clone());
            by_line.insert(line, t);
        }
        persist_line_cache(&cache);
    }
    Ok(Translation {
        lines: map_lines(original_lines, &by_line),
        origin: Origin::Provider { provider, fallback_reason },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn deduplica_y_salta_vacias() {
        let l = lines(&["Hola", "", "  Hola ", "♪", "Adiós", "   ", "1, 2"]);
        assert_eq!(unique_lines(&l), lines(&["Hola", "Adiós"]));
    }

    #[test]
    fn detecta_texto_en_el_idioma_destino() {
        let es = lines(&[
            "El mercado abre temprano los sábados y la gente compra fruta fresca",
            "Después del mediodía los puestos cierran y las calles quedan tranquilas",
            "Por la tarde muchos vecinos salen a caminar por el parque del barrio",
        ]);
        assert!(already_in_target(&es, "ES"));
        assert!(!already_in_target(&es, "EN-US"));

        let en = lines(&[
            "The library opens at nine and the reading room fills up quickly",
            "Most visitors stay until lunch and then walk to the cafe next door",
            "In the evening the staff sorts the returned books onto the shelves",
        ]);
        assert!(already_in_target(&en, "EN-US"));
        assert!(!already_in_target(&en, "ES"));
    }

    #[test]
    fn codigos_de_libretranslate() {
        assert_eq!(libre_code("EN-US"), "en");
        assert_eq!(libre_code("PT-BR"), "pt");
        assert_eq!(libre_code("ZH"), "zh");
    }

    #[test]
    fn mapea_lineas_repetidas() {
        let by_line: HashMap<String, String> = [("Hola".to_string(), "Hello".to_string())].into();
        let l = lines(&["Hola", "", " Hola"]);
        assert_eq!(map_lines(&l, &by_line), lines(&["Hello", "", "Hello"]));
    }

    /// Nothing is asked for lyrics already in the target language, whatever the source sends.
    #[test]
    fn lyrics_in_the_target_language_come_first() {
        let es = lines(&[
            "El mercado abre temprano los sábados y la gente compra fruta fresca",
            "",
            "Después del mediodía los puestos cierran y las calles quedan tranquilas",
        ]);
        let sent = SourceTranslation { lang: "es".into(), lines: lines(&["Otra cosa", "", "Otra más"]) };
        for from_source in [vec![], vec![sent]] {
            // `Some` here is what keeps `translate_lyrics` from asking a provider
            let t = free_translation("spotify:track:test", "ES", &es, &from_source).unwrap();
            assert_eq!((t.origin, t.lines), (Origin::AlreadyInTarget, lines(&["", "", ""])));
        }
    }

    #[test]
    fn language_tags_of_the_sources() {
        assert_eq!(language_match("es", "ES"), Some(2));
        assert_eq!(language_match("es-419", "ES"), Some(2));
        assert_eq!(language_match("en", "EN-US"), Some(2));
        assert_eq!(language_match("en_GB", "EN-US"), Some(1));
        assert_eq!(language_match("pt-BR", "PT-BR"), Some(2));
        assert_eq!(language_match("zh-Hans-CN", "ZH"), Some(2));
        assert_eq!(language_match("zh-Hant", "ZH"), Some(1));
        assert_eq!(language_match("zh-Latn", "ZH"), None);
        assert_eq!(language_match("fr", "ES"), None);
        assert_eq!(language_match("", "ES"), None);
    }

    #[test]
    fn translation_that_came_with_the_lyrics() {
        let original = lines(&["Copper rain", "", "Two roofs", "Old map", "Slow tide"]);
        let t = |lang: &str, v: &[&str]| SourceTranslation { lang: lang.into(), lines: lines(v) };
        let nothing_saved = |_: &str| None;
        let es = t("es", &["Lluvia de cobre", "", "Dos tejados", "", "//"]);
        let get = |all: &[SourceTranslation]| from_lyrics_source(&original, all, "ES", nothing_saved);

        // the empty and the filler lines stay empty, or take the saved translation
        assert_eq!(get(&[es.clone()]).unwrap(), lines(&["Lluvia de cobre", "", "Dos tejados", "", ""]));
        let saved = |l: &str| (l == "Old map").then(|| "Mapa viejo".to_string());
        assert_eq!(from_lyrics_source(&original, &[es.clone()], "ES", saved).unwrap()[3], "Mapa viejo");

        // another language, less than half of the lines, or misaligned: not used
        assert_eq!(get(&[t("fr", &["Pluie", "", "Toits", "Carte", "Marée"])]), None);
        assert_eq!(get(&[t("es", &["Lluvia de cobre", "", "", "", ""])]), None);
        assert_eq!(get(&[t("es", &["Lluvia de cobre", "Dos tejados"])]), None);
        assert_eq!(get(&[]), None);

        // the fullest one wins
        let full = t("es-MX", &["Lluvia", "", "Tejados", "Mapa", "Marea"]);
        assert_eq!(get(&[es, full]).unwrap()[3], "Mapa");
    }

    #[test]
    fn texto_corto_se_traduce_igual() {
        let es = lines(&["Buenos días", "Hasta luego"]);
        assert!(!already_in_target(&es, "ES"));
    }
}
