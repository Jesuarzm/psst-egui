//! Consistency checks for the shared `locales/*.yml` files.

use std::collections::{BTreeMap, BTreeSet};

fn flatten(prefix: &str, value: &serde_yaml::Value, out: &mut BTreeMap<String, String>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (k, v) in map {
                let key = k.as_str().unwrap_or_default();
                if key.starts_with('_') {
                    continue;
                }
                let full = if prefix.is_empty() { key.to_string() } else { format!("{prefix}.{key}") };
                flatten(&full, v, out);
            }
        }
        serde_yaml::Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        other => panic!("{prefix}: unexpected value {other:?}"),
    }
}

fn load(lang: &str) -> BTreeMap<String, String> {
    let path = format!("{}/../locales/{lang}.yml", env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(&path).unwrap();
    let mut out = BTreeMap::new();
    flatten("", &serde_yaml::from_str(&raw).unwrap(), &mut out);
    out
}

fn placeholders(s: &str) -> BTreeSet<String> {
    s.split("%{").skip(1).filter_map(|rest| rest.split_once('}').map(|(name, _)| name.to_string())).collect()
}

#[test]
fn locales_have_same_keys_and_placeholders() {
    let en = load("en");
    let es = load("es");
    let en_keys: BTreeSet<_> = en.keys().collect();
    let es_keys: BTreeSet<_> = es.keys().collect();
    assert_eq!(en_keys, es_keys, "en.yml and es.yml keys differ");
    for (key, text) in &en {
        assert_eq!(placeholders(text), placeholders(&es[key]), "placeholders differ for {key}");
    }
}

#[test]
fn t_uses_requested_locale() {
    assert_eq!(t!("backend.deepl_quota", locale = "en"), "the DeepL quota is used up");
    assert_eq!(t!("backend.deepl_quota", locale = "es"), "se acabó la cuota de DeepL");
    assert_eq!(t!("backend.login_failed", locale = "en", error = "boom"), "could not log in: boom");
    assert_eq!(t!("language_name", locale = "es"), "Español");
}
