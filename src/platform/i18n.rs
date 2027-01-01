use std::collections::HashMap;
use std::sync::OnceLock;

use parking_lot::RwLock;

use crate::config::Config;
use crate::platform::logging;

static I18N: OnceLock<I18nService> = OnceLock::new();
const DEFAULT_LOCALE: &str = "zh_CN";
type LangMap = HashMap<String, String>;
type LocaleTranslations = HashMap<String, LangMap>;
type ModTranslations = HashMap<String, LocaleTranslations>;

pub fn init(config: &Config) {
    let service = I18N.get_or_init(I18nService::new);
    service.configure(config);
}

pub fn tr(key: &str) -> String {
    // Early replay paths (DllMain-stage diagnostics) write to the console
    // before bootstrap runs init(), so translations must work from the first
    // call; init() only applies the configured locale on top of the bundled
    // default later.
    I18N.get_or_init(I18nService::new)
        .translate(key)
        .unwrap_or_else(|| key.to_string())
}

pub fn current_locale() -> String {
    I18N.get()
        .map(I18nService::current_locale)
        .unwrap_or_else(|| DEFAULT_LOCALE.to_string())
}

pub fn tr_for(owner_name: &str, key: &str) -> String {
    I18N.get_or_init(I18nService::new)
        .translate_for(owner_name, key)
        .unwrap_or_else(|| key.to_string())
}

/// Mods register already-embedded language text directly through the SDK.
/// No language file is extracted to disk.
pub fn register_mod_lang(owner_name: &str, locale: &str, content: &str) -> bool {
    I18N.get()
        .map(|service| service.register_mod_lang(owner_name, locale, content))
        .unwrap_or(false)
}

struct ConfiguredLanguage {
    locale: String,
    translations: LangMap,
}

impl ConfiguredLanguage {
    fn new() -> Self {
        Self {
            locale: DEFAULT_LOCALE.to_string(),
            translations: bundled_lang_map(false),
        }
    }

    fn configure(&mut self, locale: String) {
        // New and unsupported locales use the same embedded fallback. Early
        // diagnostics have already parsed it, so do not parse it a second time.
        // Only English changes the actual bundled lookup table.
        if (self.locale == "en_US") != (locale == "en_US") {
            self.translations = bundled_lang_map(locale == "en_US");
        }
        self.locale = locale;
    }
}

struct I18nService {
    language: RwLock<ConfiguredLanguage>,
    mod_translations: RwLock<ModTranslations>,
}

impl I18nService {
    fn new() -> Self {
        // The bundled map must be present from construction: DllMain-stage
        // diagnostics replay through tr() long before bootstrap configure()
        // applies the configured locale.
        Self {
            language: RwLock::new(ConfiguredLanguage::new()),
            mod_translations: RwLock::new(HashMap::new()),
        }
    }

    fn configure(&self, config: &Config) {
        let locale = normalize_locale_name(&config.default_locale);
        self.language.write().configure(locale.clone());
        logging::info_message(&format!(
            "i18n ready: locale={} source=embedded-dll hot_reload=disabled",
            locale
        ));
    }

    fn translate(&self, key: &str) -> Option<String> {
        self.language.read().translations.get(key).cloned()
    }

    fn translate_for(&self, owner_name: &str, key: &str) -> Option<String> {
        // Keep locale and its fallback table consistent for the whole lookup,
        // and borrow the locale rather than allocating a String per Mod lookup.
        let language = self.language.read();
        let locale = language.locale.as_str();
        let normalized_owner = owner_name.trim();
        if !normalized_owner.is_empty() {
            let mod_translations = self.mod_translations.read();
            if let Some(locales) = mod_translations.get(normalized_owner) {
                if let Some(value) = locales
                    .get(locale)
                    .and_then(|translations| translations.get(key))
                    .cloned()
                {
                    return Some(value);
                }
                if locale != DEFAULT_LOCALE {
                    if let Some(value) = locales
                        .get(DEFAULT_LOCALE)
                        .and_then(|translations| translations.get(key))
                        .cloned()
                    {
                        return Some(value);
                    }
                }
            }
        }
        language.translations.get(key).cloned()
    }

    fn current_locale(&self) -> String {
        self.language.read().locale.clone()
    }

    fn register_mod_lang(&self, owner_name: &str, locale: &str, content: &str) -> bool {
        let owner_name = owner_name.trim();
        if owner_name.is_empty() {
            return false;
        }

        let locale = normalize_locale_name(locale);
        let translations = parse_lang_map(content);
        if translations.is_empty() {
            logging::warn_message(&format!(
                "i18n mod locale ignored: owner={} locale={} entries=0",
                owner_name, locale
            ));
            return false;
        }

        let entry_count = translations.len();
        self.mod_translations
            .write()
            .entry(owner_name.to_string())
            .or_default()
            .insert(locale.clone(), translations);
        logging::info_message(&format!(
            "i18n mod locale registered: owner={} locale={} entries={} source=memory",
            owner_name, locale, entry_count
        ));
        true
    }
}

fn normalize_locale_name(locale: &str) -> String {
    let locale = locale.trim();
    if locale.is_empty() {
        return DEFAULT_LOCALE.to_string();
    }
    let mut parts = locale.split(['-', '_']);
    let language = parts.next().unwrap_or("zh");
    let Some(region) = parts.next() else { return language.to_ascii_lowercase(); };
    // Keep exactly the first two components. Both delimiters are ASCII,
    // so byte offsets derived from them always land on UTF-8 boundaries.
    let separator = language.len();
    let mut normalized = locale[..separator + 1 + region.len()].to_owned();
    normalized[..separator].make_ascii_lowercase();
    normalized[separator + 1..].make_ascii_uppercase();
    if locale.as_bytes()[separator] == b'-' {
        normalized.replace_range(separator..separator + 1, "_");
    }
    normalized
}

fn bundled_lang_map(english: bool) -> LangMap {
    let mut map = parse_lang_map(include_str!("../../resources/lang/zh_CN.lang"));
    if english {
        map.extend(parse_lang_map(include_str!("../../resources/lang/en_US.lang")));
    }
    map
}

fn parse_lang_map(content: &str) -> LangMap {
    let mut map = HashMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.is_empty() {
            map.insert(key.to_string(), value.trim().replace("\\n", "\n"));
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_reuses_default_for_other_fallback_locales() {
        let mut language = ConfiguredLanguage::new();
        let expected = parse_lang_map(include_str!("../../resources/lang/zh_CN.lang"));
        for locale in ["zh-CN", "ja-JP", "ko-KR", "zh_TW", "", "fr_FR"] {
            language.configure(normalize_locale_name(locale));
            assert_eq!(language.translations, expected);
        }
        language.configure(normalize_locale_name("en-US"));
        let mut english = expected.clone();
        english.extend(parse_lang_map(include_str!("../../resources/lang/en_US.lang")));
        assert_eq!(language.translations, english);
        language.configure(normalize_locale_name("zh-CN"));
        assert_eq!(language.translations, expected);
    }

    #[test]
    fn mod_lookup_retains_current_locale_default_and_bundled_fallback() {
        let service = I18nService::new();
        let mut locales = LocaleTranslations::new();
        locales.insert("zh_CN".to_string(), parse_lang_map("both=默认\nonly_default=后备"));
        locales.insert("en_US".to_string(), parse_lang_map("both=English\nonly_en=English only"));
        service.mod_translations.write().insert("example".to_string(), locales);
        service.language.write().configure("en_US".to_string());
        assert_eq!(service.translate_for(" example ", "both").as_deref(), Some("English"));
        assert_eq!(service.translate_for("example", "only_default").as_deref(), Some("后备"));
        assert_eq!(service.translate_for("example", "only_en").as_deref(), Some("English only"));
        service.language.write().configure("ja_JP".to_string());
        assert_eq!(service.translate_for("example", "both").as_deref(), Some("默认"));
        assert_eq!(service.translate_for("example", "only_en"), None);
        let language = service.language.read();
        let key = language.translations.keys().next().unwrap().clone();
        let expected = language.translations.get(&key).cloned();
        drop(language);
        assert_eq!(service.translate_for("unknown", &key), expected);
        assert_eq!(service.translate_for("", &key), expected);
    }

    #[test]
    fn locale_normalization_keeps_first_two_components_and_unicode() {
        for (input, expected) in [
            ("", "zh_CN"), ("  EN-us  ", "en_US"), ("zh_CN_EXTRA", "zh_CN"),
            ("日本_gb-extra", "日本_GB"), ("ZH-中文-🚀", "zh_中文"),
            ("a---x", "a_"), ("_US", "_US"), ("zh", "zh"), ("中-🚀", "中_🚀"),
        ] {
            assert_eq!(normalize_locale_name(input), expected, "{input:?}");
        }
    }

}
