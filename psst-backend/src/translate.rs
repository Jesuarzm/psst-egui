use std::{
    collections::HashMap,
    env,
    sync::{Mutex, OnceLock},
};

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

/// Líneas con texto, sin repetir (los coros se mandan una sola vez).
fn unique_lines(lines: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && seen.insert(*l))
        .map(str::to_string)
        .collect()
}

/// Traducción de una letra, línea a línea (vacía donde no hace falta).
pub struct Translation {
    pub lines: Vec<String>,
    /// quién tradujo en este pedido; `None` si todo salió de caché
    pub provider: Option<Provider>,
    /// motivo del respaldo, si tradujo el proveedor secundario
    pub fallback_reason: Option<String>,
    /// la letra ya estaba en el idioma de destino
    pub already_in_target: bool,
}

fn map_lines(original_lines: &[String], by_line: &HashMap<String, String>) -> Vec<String> {
    original_lines
        .iter()
        .map(|l| by_line.get(l.trim()).cloned().unwrap_or_default())
        .collect()
}

/// Traducción sin pedir nada a ningún proveedor (cachés o letra ya en el
/// idioma de destino). `None` si faltaría al menos una línea.
pub fn cached_translation(track_uri: &str, target_lang: &str, original_lines: &[String]) -> Option<Translation> {
    let from_cache = |lines| Translation { lines, provider: None, fallback_reason: None, already_in_target: false };
    if let Some(cached) = song_cache().get(&format!("{track_uri}:{target_lang}")) {
        return Some(from_cache(cached.clone()));
    }
    if already_in_target(original_lines, target_lang) {
        return Some(Translation { already_in_target: true, ..from_cache(vec![String::new(); original_lines.len()]) });
    }
    let cache = line_cache().lock().unwrap();
    let mut by_line = HashMap::new();
    for line in unique_lines(original_lines) {
        let translated = cache.get(&line_key(target_lang, &line))?;
        by_line.insert(line, translated.clone());
    }
    Some(from_cache(map_lines(original_lines, &by_line)))
}

/// Traduce la letra pidiendo al proveedor solo las líneas que no están en caché.
pub fn translate_lyrics(
    track_uri: &str,
    target_lang: &str,
    original_lines: &[String],
    options: Options,
) -> Result<Translation, String> {
    if let Some(cached) = cached_translation(track_uri, target_lang, original_lines) {
        return Ok(cached);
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
        provider: Some(provider),
        fallback_reason,
        already_in_target: false,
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
        let l = lines(&["Hola", "", "  Hola ", "Adiós", "   "]);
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

    #[test]
    fn texto_corto_se_traduce_igual() {
        let es = lines(&["Buenos días", "Hasta luego"]);
        assert!(!already_in_target(&es, "ES"));
    }
}
