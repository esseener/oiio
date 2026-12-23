/*
 * [INPUT]: depends only on Rust std (std::borrow::Cow, std::sync::atomic, std::env)
 * [OUTPUT]: exports Locale, current_locale, is_zh, set_locale,
 *           set_locale_from_config, lookup_zh, tr, tr_str, tr_owned, dict_len
 * [POS]: root of jcode-desktop-i18n; owns locale state and binary-search lookup
 *        across the four sorted dictionary modules
 * [PROTOCOL]: Update this header on change, then check CLAUDE.md
 */

use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};

mod dict_account;
mod dict_core;
mod dict_panel;
mod dict_workspace;

/// UI language. `ZhCn` is the Chinese release default; `En` preserves upstream
/// English strings verbatim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Locale {
    ZhCn,
    En,
}

impl Locale {
    /// Parse an environment or config language tag. Ignores case and whitespace.
    pub fn parse(raw: &str) -> Option<Locale> {
        let value = raw.trim();
        if value.eq_ignore_ascii_case("zh")
            || value.eq_ignore_ascii_case("zh-cn")
            || value.eq_ignore_ascii_case("zh_cn")
            || value.eq_ignore_ascii_case("zh-hans")
            || value.eq_ignore_ascii_case("cn")
            || value.eq_ignore_ascii_case("chinese")
        {
            Some(Locale::ZhCn)
        } else if value.eq_ignore_ascii_case("en")
            || value.eq_ignore_ascii_case("en-us")
            || value.eq_ignore_ascii_case("en_us")
            || value.eq_ignore_ascii_case("english")
        {
            Some(Locale::En)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Locale::ZhCn => "zh-CN",
            Locale::En => "en",
        }
    }
}

const UNINITIALIZED: u8 = 0;
const ZH_CN: u8 = 1;
const EN: u8 = 2;

static LOCALE: AtomicU8 = AtomicU8::new(UNINITIALIZED);

fn encode(locale: Locale) -> u8 {
    match locale {
        Locale::ZhCn => ZH_CN,
        Locale::En => EN,
    }
}

fn decode(raw: u8) -> Option<Locale> {
    match raw {
        ZH_CN => Some(Locale::ZhCn),
        EN => Some(Locale::En),
        _ => None,
    }
}

/// Default locale when neither the environment nor the config selects one.
/// Test builds stay on English so upstream English assertions remain valid.
fn default_locale() -> Locale {
    if let Some(raw) = std::env::var_os("JCODE_DESKTOP_LANG") {
        if let Some(locale) = Locale::parse(raw.to_string_lossy().as_ref()) {
            return locale;
        }
    }
    if cfg!(any(test, feature = "test-support")) {
        Locale::En
    } else {
        Locale::ZhCn
    }
}

pub fn current_locale() -> Locale {
    let stored = LOCALE.load(Ordering::Relaxed);
    match decode(stored) {
        Some(locale) => locale,
        None => {
            let locale = default_locale();
            LOCALE.store(encode(locale), Ordering::Relaxed);
            locale
        }
    }
}

pub fn is_zh() -> bool {
    current_locale() == Locale::ZhCn
}

pub fn set_locale(locale: Locale) {
    LOCALE.store(encode(locale), Ordering::Relaxed);
}

/// Apply the language from the user's config. `JCODE_DESKTOP_LANG` always
/// wins when it holds a recognized tag; test builds keep English when the
/// config leaves the language unset.
pub fn set_locale_from_config(language: Option<&str>) {
    if let Some(raw) = std::env::var_os("JCODE_DESKTOP_LANG") {
        if let Some(locale) = Locale::parse(raw.to_string_lossy().as_ref()) {
            set_locale(locale);
            return;
        }
    }
    if let Some(locale) = language.and_then(Locale::parse) {
        set_locale(locale);
    } else {
        set_locale(default_locale());
    }
}

/// Look up the Chinese string for a static English key across every catalog.
/// Each table is strictly sorted, so the lookup is an allocation-free binary
/// search.
pub fn lookup_zh(en: &str) -> Option<&'static str> {
    for entries in [
        dict_core::ENTRIES,
        dict_workspace::ENTRIES,
        dict_panel::ENTRIES,
        dict_account::ENTRIES,
    ] {
        if let Ok(index) = entries.binary_search_by_key(&en, |&(key, _)| key) {
            return Some(entries[index].1);
        }
    }
    None
}

/// Translate a static English string. English locale returns the input
/// untouched; Chinese locale returns the catalog string or the English key.
pub fn tr(en: &'static str) -> &'static str {
    if current_locale() == Locale::En {
        return en;
    }
    lookup_zh(en).unwrap_or(en)
}

/// Translate a borrowed English string without allocating.
pub fn tr_str<'a>(en: &'a str) -> Cow<'a, str> {
    if current_locale() == Locale::ZhCn {
        if let Some(zh) = lookup_zh(en) {
            return Cow::Borrowed(zh);
        }
    }
    Cow::Borrowed(en)
}

/// Owned translation for callers that need a `String`.
pub fn tr_owned(en: &str) -> String {
    tr_str(en).into_owned()
}

/// Total number of catalog entries across all four tables.
pub fn dict_len() -> usize {
    dict_core::ENTRIES.len()
        + dict_workspace::ENTRIES.len()
        + dict_panel::ENTRIES.len()
        + dict_account::ENTRIES.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLES: [&[(&str, &str)]; 4] = [
        dict_core::ENTRIES,
        dict_workspace::ENTRIES,
        dict_panel::ENTRIES,
        dict_account::ENTRIES,
    ];

    #[test]
    fn all_dictionaries_are_sorted_unique_and_non_empty() {
        let mut total = 0;
        let mut all_keys: Vec<&str> = Vec::new();
        for entries in TABLES {
            assert!(!entries.is_empty(), "dictionary table must not be empty");
            total += entries.len();
            for window in entries.windows(2) {
                let (previous, next) = (window[0].0, window[1].0);
                assert!(
                    previous < next,
                    "dictionary keys must be strictly ascending: {previous:?} !< {next:?}"
                );
            }
            for &(key, value) in entries {
                assert!(!key.is_empty(), "dictionary key must not be empty");
                assert!(!value.is_empty(), "dictionary value must not be empty");
                all_keys.push(key);
            }
        }
        assert_eq!(total, dict_len());
        let unique: std::collections::BTreeSet<&str> = all_keys.iter().copied().collect();
        assert_eq!(unique.len(), all_keys.len(), "keys must be unique across tables");
    }

    #[test]
    fn tr_respects_locale_and_falls_back_cleanly() {
        let sample_key = dict_core::ENTRIES[0].0;
        let sample_zh = dict_core::ENTRIES[0].1;
        let missing = "No Dictionary Entry For This Key";

        set_locale(Locale::En);
        assert!(!is_zh());
        assert_eq!(tr(sample_key), sample_key);
        assert_eq!(tr(missing), missing);
        assert!(matches!(tr_str(missing), Cow::Borrowed(text) if text == missing));
        assert_eq!(tr_owned(missing), missing);

        set_locale(Locale::ZhCn);
        assert!(is_zh());
        assert_eq!(tr(sample_key), sample_zh);
        assert_eq!(tr(missing), missing);
        assert_eq!(tr_str(sample_key), sample_zh);
        assert!(matches!(tr_str(sample_key), Cow::Borrowed(_)));
        assert_eq!(tr_owned(sample_key), sample_zh);
        assert!(lookup_zh(missing).is_none());

        // Every catalog entry resolves from Chinese and from any table.
        for entries in TABLES {
            for &(key, zh) in entries {
                assert_eq!(tr(key), zh, "missing translation for {key:?}");
                assert_eq!(lookup_zh(key), Some(zh));
            }
        }

        set_locale(Locale::En);
    }

    #[test]
    fn oiio_update_and_about_strings_are_translated() {
        for (key, zh) in [
            (
                "Powered by Jcode core · Minimal, lightweight, fast",
                "由 Jcode 内核驱动 · 极简、轻量、高效",
            ),
            ("Software updates & about", "软件更新与关于"),
            ("Check for updates", "检查更新"),
            ("Update now", "立即更新"),
            ("Restart to apply update", "立即重启生效"),
            ("Checking for OiiO updates…", "正在检查 OiiO 更新…"),
            ("OiiO is already checking for updates.", "OiiO 已在检查更新。"),
            (
                "An OiiO update is downloading in the background.",
                "OiiO 更新正在后台下载。",
            ),
            ("OiiO is in beta testing", "OiiO 正在 Beta 测试中"),
        ] {
            assert_eq!(lookup_zh(key), Some(zh), "{key}");
        }
        // The unavailable message must describe the real OiiO online update,
        // never the retired built-in-updates-disabled copy.
        let unavailable =
            lookup_zh("Automatic updates are unavailable in this build of OiiO.")
                .expect("unavailable-updates translation");
        assert!(unavailable.contains("OiiO"));
        assert!(!unavailable.contains("已关闭"));
        assert!(lookup_zh("Automatic updates are unavailable in this build of Jcode Desktop.").is_none());
        assert!(lookup_zh("Jcode Desktop is in beta testing").is_none());
        assert!(lookup_zh("Checking for Jcode Desktop updates…").is_none());
    }

    #[test]
    fn locale_parse_and_as_str_cover_all_aliases() {
        for raw in ["zh", "zh-CN", " ZH_cn ", "zh-Hans", "cn", "Chinese"] {
            assert_eq!(Locale::parse(raw), Some(Locale::ZhCn), "{raw:?}");
        }
        for raw in ["en", "en-US", " EN_us ", "English"] {
            assert_eq!(Locale::parse(raw), Some(Locale::En), "{raw:?}");
        }
        for raw in ["", "  ", "fr", "zh-tw", "jp"] {
            assert_eq!(Locale::parse(raw), None, "{raw:?}");
        }
        assert_eq!(Locale::ZhCn.as_str(), "zh-CN");
        assert_eq!(Locale::En.as_str(), "en");
    }
}
